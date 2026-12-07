//! Embedded pictures: cover art and the other images a tag can carry.
//!
//! Every format we write labels a picture with one of the 21 kinds ID3v2 defined
//! ([`PictureKind`]), except MP4, whose `covr` atom has no kinds and is read as front
//! covers. A [`Picture`] holds its bytes behind an [`Arc`], so the same cover proposed for
//! every track of an album is held, and hashed, once.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// The largest picture we accept: what fits in a FLAC metadata block (16 MiB) with room
/// for the block's own fields.
pub const MAX_PICTURE_SIZE: usize = (1 << 24) - 1 - 64 * 1024;

macro_rules! kinds {
    ($($variant:ident = $code:literal, $name:literal, $label:literal;)*) => {
        /// What a picture shows, using ID3v2's picture types (FLAC and Vorbis comments share
        /// them).
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[derive(Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum PictureKind {
            $(#[doc = $label] $variant,)*
        }

        impl PictureKind {
            /// Every kind, in code order.
            pub const ALL: &[Self] = &[$(Self::$variant,)*];

            /// The ID3v2 / FLAC picture type code.
            #[must_use]
            pub fn code(self) -> u8 {
                match self { $(Self::$variant => $code,)* }
            }

            /// The kind with this code, if it's one of the 21 defined.
            #[must_use]
            pub fn from_code(code: u32) -> Option<Self> {
                match code { $($code => Some(Self::$variant),)* _ => None }
            }

            /// A stable machine name, e.g. `front_cover`.
            #[must_use]
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name,)* }
            }

            fn label(self) -> &'static str {
                match self { $(Self::$variant => $label,)* }
            }
        }
    };
}

kinds! {
    Other = 0, "other", "other picture";
    FileIcon = 1, "file_icon", "32×32 PNG file icon";
    OtherFileIcon = 2, "other_file_icon", "other file icon";
    FrontCover = 3, "front_cover", "front cover";
    BackCover = 4, "back_cover", "back cover";
    Leaflet = 5, "leaflet", "leaflet page";
    Media = 6, "media", "media (the disc itself)";
    LeadArtist = 7, "lead_artist", "lead artist";
    Artist = 8, "artist", "artist";
    Conductor = 9, "conductor", "conductor";
    Band = 10, "band", "band";
    Composer = 11, "composer", "composer";
    Lyricist = 12, "lyricist", "lyricist";
    RecordingLocation = 13, "recording_location", "recording location";
    DuringRecording = 14, "during_recording", "during recording";
    DuringPerformance = 15, "during_performance", "during performance";
    ScreenCapture = 16, "screen_capture", "movie or video screen capture";
    BrightFish = 17, "bright_fish", "a bright coloured fish";
    Illustration = 18, "illustration", "illustration";
    BandLogo = 19, "band_logo", "band or artist logo";
    PublisherLogo = 20, "publisher_logo", "publisher or studio logo";
}

impl fmt::Display for PictureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl FromStr for PictureKind {
    type Err = String;

    /// The machine name (`front_cover`).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|k| k.name() == s)
            .ok_or_else(|| format!("unknown picture kind {s:?}"))
    }
}

/// A picture's content hash: 128-bit FNV-1a over its bytes. It identifies pictures in
/// previews, the journal and the journal's picture store; it isn't meant to resist
/// deliberate collisions, and the store compares bytes before trusting a match.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PictureHash([u8; 16]);

impl PictureHash {
    /// Hash some bytes.
    #[must_use]
    pub fn of(data: &[u8]) -> Self {
        const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
        let hash = data
            .iter()
            .fold(OFFSET, |h, &b| (h ^ u128::from(b)).wrapping_mul(PRIME));
        Self(hash.to_be_bytes())
    }
}

impl fmt::Display for PictureHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for PictureHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PictureHash({self})")
    }
}

impl FromStr for PictureHash {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || format!("not a picture hash: {s:?}");
        if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad());
        }
        let mut bytes = [0; 16];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
        }
        Ok(Self(bytes))
    }
}

impl Serialize for PictureHash {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PictureHash {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// An image to embed, or one read from a file.
#[derive(Clone)]
pub struct Picture {
    mime: String,
    description: String,
    data: Arc<[u8]>,
    hash: PictureHash,
}

impl Picture {
    /// A picture, checked: `data` must be non-empty and at most [`MAX_PICTURE_SIZE`]
    /// bytes, `mime` printable ASCII (FLAC's rule), and `description` free of NUL (which
    /// ends it in ID3v2 and APE).
    ///
    /// # Errors
    /// [`InvalidPicture`] saying which rule it broke.
    pub fn new(
        mime: impl Into<String>,
        description: impl Into<String>,
        data: impl Into<Arc<[u8]>>,
    ) -> Result<Self, InvalidPicture> {
        let (mime, description, data) = (mime.into(), description.into(), data.into());
        let invalid = |reason: &str| Err(InvalidPicture(reason.to_owned()));
        if data.is_empty() {
            return invalid("the image is empty");
        }
        if data.len() > MAX_PICTURE_SIZE {
            return invalid("the image is larger than 16 MB");
        }
        if !mime.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
            return invalid("the MIME type isn't printable ASCII");
        }
        if description.contains('\0') {
            return invalid("the description contains a NUL character");
        }
        if description.len() > 64 * 1024 {
            return invalid("the description is longer than 64 KiB");
        }
        Ok(Self::from_file(mime, description, data))
    }

    /// A picture with its MIME type worked out from its first bytes: JPEG, PNG, WebP, GIF
    /// or BMP.
    ///
    /// # Errors
    /// [`InvalidPicture`] if the format isn't one of those, or as for [`Picture::new`].
    pub fn from_image(
        description: impl Into<String>,
        data: impl Into<Arc<[u8]>>,
    ) -> Result<Self, InvalidPicture> {
        let data = data.into();
        let mime = sniff_mime(&data)
            .ok_or_else(|| InvalidPicture("not a JPEG, PNG, WebP, GIF or BMP image".into()))?;
        Self::new(mime, description, data)
    }

    /// A picture as found in a file, not checked: files can hold ones `new` would refuse.
    pub(crate) fn from_file(mime: String, description: String, data: Arc<[u8]>) -> Self {
        let hash = PictureHash::of(&data);
        Self {
            mime,
            description,
            data,
            hash,
        }
    }

    /// The MIME type, as stored (it may be empty, or something like `image/jpg`).
    #[must_use]
    pub fn mime(&self) -> &str {
        &self.mime
    }

    /// The description; usually empty.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The image bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// The image bytes, shared.
    #[must_use]
    pub fn shared_data(&self) -> Arc<[u8]> {
        Arc::clone(&self.data)
    }

    /// The image's width and height in pixels, from its header (see [`image_dimensions`]).
    #[must_use]
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        image_dimensions(&self.data)
    }

    /// A file extension for exporting the image (`jpg`, `png`…), from its content, else its
    /// MIME type.
    #[must_use]
    pub fn extension(&self) -> Option<&'static str> {
        let mime = sniff_mime(&self.data).unwrap_or(self.mime.as_str());
        Some(match mime.to_ascii_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => "jpg",
            "image/png" => "png",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/bmp" => "bmp",
            _ => return None,
        })
    }

    /// The content hash of [`Picture::data`].
    #[must_use]
    pub fn hash(&self) -> PictureHash {
        self.hash
    }

    /// What identifies this picture without its bytes.
    #[must_use]
    pub fn to_ref(&self) -> PictureRef {
        PictureRef {
            mime: self.mime.clone(),
            description: self.description.clone(),
            size: self.data.len() as u64,
            hash: self.hash,
        }
    }
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash
            && self.mime == other.mime
            && self.description == other.description
            && self.data == other.data
    }
}

impl Eq for Picture {}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Picture")
            .field("mime", &self.mime)
            .field("description", &self.description)
            .field("size", &self.data.len())
            .field("hash", &self.hash)
            .finish()
    }
}

/// How much of an image [`image_dimensions`] may need: every header field it reads lies
/// within this many bytes of the start in real files (a JPEG's frame header can follow
/// tens of KiB of EXIF and colour profile data; the furthest in the test library is at
/// 48 KiB).
pub const IMAGE_HEADER_LEN: usize = 64 * 1024;

/// An image's width and height in pixels, read from its header without decoding it:
/// JPEG, PNG, WebP, GIF and BMP. `None` for other formats or a header that doesn't parse.
/// The first [`IMAGE_HEADER_LEN`] bytes are enough.
#[must_use]
pub fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let le16 = |at: usize| {
        Some(u32::from(u16::from_le_bytes(
            data.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let le24 = |at: usize| {
        let b = data.get(at..at + 3)?;
        Some(u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16)
    };
    let le32 = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let dims = match sniff_mime(data)? {
        "image/jpeg" => jpeg_dimensions(data)?,
        // The IHDR chunk always comes first.
        "image/png" if data.get(12..16)? == b"IHDR" => (be32(16)?, be32(20)?),
        "image/gif" => (le16(6)?, le16(8)?),
        // Height is negative for top-down bitmaps.
        "image/bmp" => (le32(18)?, le32(22)?.cast_signed().unsigned_abs()),
        "image/webp" => match data.get(12..16)? {
            b"VP8 " => (le16(26)? & 0x3fff, le16(28)? & 0x3fff),
            b"VP8L" if data.get(20) == Some(&0x2f) => {
                let bits = le32(21)?;
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        },
        _ => return None,
    };
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

/// A JPEG's size from its frame header: the first SOF marker of any coding process
/// (baseline, extended, progressive, lossless, arithmetic), skipping the segments before
/// it. A height of 0 (set later by a DNL marker) gives 0, which the caller refuses.
fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| {
        Some(u32::from(u16::from_be_bytes(
            data.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let mut at = 2; // after SOI
    loop {
        if *data.get(at)? != 0xff {
            return None;
        }
        match *data.get(at + 1)? {
            // Fill byte before a marker.
            0xff => at += 1,
            // Markers with no segment.
            0x01 | 0xd0..=0xd8 => at += 2,
            // SOFn; C4 (DHT), C8 (reserved) and CC (DAC) share the range but aren't frames.
            0xc0..=0xcf if !matches!(data[at + 1], 0xc4 | 0xc8 | 0xcc) => {
                return Some((be16(at + 7)?, be16(at + 5)?));
            }
            // Image data or the end, with no frame header before it.
            0xd9 | 0xda => return None,
            _ => {
                let len = usize::try_from(be16(at + 2)?).ok()?;
                if len < 2 {
                    return None;
                }
                at += 2 + len;
            }
        }
    }
}

/// The MIME type of common image formats, from their magic bytes.
#[must_use]
pub fn sniff_mime(data: &[u8]) -> Option<&'static str> {
    Some(match data {
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => "image/png",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [b'B', b'M', ..] => "image/bmp",
        _ => return None,
    })
}

/// A picture that [`Picture::new`] refused, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPicture(pub String);

impl fmt::Display for InvalidPicture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid picture: {}", self.0)
    }
}

impl std::error::Error for InvalidPicture {}

/// A picture as a library scan lists it: what it is, without reading or hashing its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PictureInfo {
    /// What it shows.
    pub kind: PictureKind,
    /// The MIME type, as stored.
    pub mime: String,
    /// The description; usually empty.
    pub description: String,
    /// The image's size in bytes.
    pub size: u64,
    /// Width and height in pixels, from the image header (see [`image_dimensions`]);
    /// `None` if it couldn't be read.
    pub dimensions: Option<(u32, u32)>,
}

impl PictureInfo {
    /// How a picture of this kind is listed.
    #[must_use]
    pub fn of(kind: PictureKind, picture: &Picture) -> Self {
        Self {
            kind,
            mime: picture.mime().to_owned(),
            description: picture.description().to_owned(),
            size: picture.data().len() as u64,
            dimensions: picture.dimensions(),
        }
    }
}

/// A picture identified by its hash, as previews show and the journal records it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PictureRef {
    /// The MIME type, as stored.
    pub mime: String,
    /// The description; usually empty.
    pub description: String,
    /// The image's size in bytes.
    pub size: u64,
    /// The image's content hash.
    pub hash: PictureHash,
}

impl fmt::Display for PictureRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mime = if self.mime.is_empty() {
            "(no type)"
        } else {
            &self.mime
        };
        write!(f, "{mime}, {}", Size(self.size))?;
        if !self.description.is_empty() {
            write!(f, ", {:?}", self.description)?;
        }
        Ok(())
    }
}

/// "812 B", "137 KiB", "11.4 MiB".
struct Size(u64);

impl fmt::Display for Size {
    #[allow(clippy::cast_precision_loss)] // sizes are shown rounded anyway
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            n if n < 1024 => write!(f, "{n} B"),
            n if n < 1024 * 1024 => write!(f, "{} KiB", (n + 512) / 1024),
            n => write!(f, "{:.1} MiB", n as f64 / (1024.0 * 1024.0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip() {
        for (i, kind) in PictureKind::ALL.iter().enumerate() {
            assert_eq!(usize::from(kind.code()), i);
            assert_eq!(PictureKind::from_code(u32::from(kind.code())), Some(*kind));
            assert_eq!(kind.name().parse::<PictureKind>(), Ok(*kind));
        }
        assert_eq!(PictureKind::from_code(21), None);
        assert_eq!(PictureKind::FrontCover.to_string(), "front cover");
    }

    #[test]
    fn hash_known_values_and_text_form() {
        // Published FNV-1a 128-bit test vectors.
        assert_eq!(
            PictureHash::of(b"").to_string(),
            "6c62272e07bb014262b821756295c58d"
        );
        assert_eq!(
            PictureHash::of(b"a").to_string(),
            "d228cb696f1a8caf78912b704e4a8964"
        );
        let h = PictureHash::of(b"cover");
        assert_eq!(h.to_string().parse::<PictureHash>(), Ok(h));
        assert!("xyz".parse::<PictureHash>().is_err());
    }

    #[test]
    fn pictures_are_checked() {
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0, 0];
        let p = Picture::from_image("", &jpeg[..]).unwrap();
        assert_eq!(p.mime(), "image/jpeg");
        assert_eq!(p.to_ref().to_string(), "image/jpeg, 6 B");
        assert!(Picture::from_image("", &b"text"[..]).is_err());
        assert!(Picture::new("image/png", "", Vec::new()).is_err());
        assert!(Picture::new("image/p\u{e9}", "", &jpeg[..]).is_err());
        assert!(Picture::new("image/png", "a\0b", &jpeg[..]).is_err());
    }

    #[test]
    fn dimensions_from_headers() {
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&[0x58, 0x02, 0x2c, 0x01]); // 600 × 300
        assert_eq!(image_dimensions(&gif), Some((600, 300)));

        let mut bmp = vec![0; 26];
        bmp[..2].copy_from_slice(b"BM");
        bmp[18..22].copy_from_slice(&500_i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-400_i32).to_le_bytes());
        assert_eq!(image_dimensions(&bmp), Some((500, 400)));

        // Extended WebP: canvas size minus one, 24-bit little-endian.
        let mut webp = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        webp.extend_from_slice(&[0; 8]);
        webp.extend_from_slice(&[0xaf, 0x04, 0x00, 0xaf, 0x04, 0x00]); // 1200 × 1200
        assert_eq!(image_dimensions(&webp), Some((1200, 1200)));

        // Lossless WebP: 14-bit width and height minus one after the 0x2f signature.
        let bits: u32 = 0x3e7 | (0x1f3 << 14); // 999, 499
        let mut lossless = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f".to_vec();
        lossless.extend_from_slice(&bits.to_le_bytes());
        assert_eq!(image_dimensions(&lossless), Some((1000, 500)));

        assert_eq!(image_dimensions(b"not an image"), None);
        let p = Picture::from_image("", gif).unwrap();
        assert_eq!(
            (p.dimensions(), p.extension()),
            (Some((600, 300)), Some("gif"))
        );
    }

    #[test]
    fn jpeg_frame_headers_after_other_segments() {
        // SOI, an APP1 of 40 KiB (as EXIF and colour profiles can be), fill bytes, then an
        // extended-sequential frame header (SOF1): 8-bit, 300 high, 640 wide.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
        let app = 40 * 1024_u16;
        jpeg.extend_from_slice(&app.to_be_bytes());
        jpeg.resize(jpeg.len() + usize::from(app) - 2, 0);
        jpeg.extend_from_slice(&[0xff, 0xff, 0xff, 0xc1, 0, 11, 8, 0x01, 0x2c, 0x02, 0x80, 1]);
        assert_eq!(image_dimensions(&jpeg), Some((640, 300)));
        assert!(jpeg.len() < IMAGE_HEADER_LEN);

        // DHT (C4) shares the SOF range but isn't a frame header.
        let mut dht = vec![0xff, 0xd8, 0xff, 0xc4, 0, 4, 0, 0];
        dht.extend_from_slice(&[0xff, 0xc0, 0, 11, 8, 0, 10, 0, 20, 3]);
        assert_eq!(image_dimensions(&dht), Some((20, 10)));

        // Truncated, image data before any frame header, a bad segment length, or a
        // height left to a later DNL marker: no answer, and no panic.
        assert_eq!(image_dimensions(&jpeg[..jpeg.len() - 3]), None);
        assert_eq!(image_dimensions(&[0xff, 0xd8, 0xff, 0xda, 0, 2]), None);
        assert_eq!(
            image_dimensions(&[0xff, 0xd8, 0xff, 0xe0, 0, 1, 0xff]),
            None
        );
        let dnl = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 0, 0, 20, 3];
        assert_eq!(image_dimensions(&dnl), None);
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(Size(812).to_string(), "812 B");
        assert_eq!(Size(140_000).to_string(), "137 KiB");
        assert_eq!(Size(12_000_000).to_string(), "11.4 MiB");
    }
}
