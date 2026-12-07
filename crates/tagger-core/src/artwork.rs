//! Decoding cover art: thumbnails, and shrinking or converting a picture before it's
//! embedded or written to a folder.
//!
//! Pictures come from files and downloads we don't control, so every decode runs under
//! [`DecodeLimits`]: the image header is checked against them before anything is
//! allocated, which defeats "decompression bombs" (a small file declaring an enormous
//! image). Only the formats [`sniff_mime`] recognises are decoded: JPEG, PNG, WebP, GIF
//! (first frame) and BMP.
//!
//! The `image` crate does the work but stays out of this crate's API: thumbnails come back
//! as plain RGBA bytes.

use std::fmt;
use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader, Limits, RgbImage};

use crate::picture::{Picture, image_dimensions, sniff_mime};

/// The most a decode may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeLimits {
    /// The longest side, in pixels, an image may have.
    pub max_side: u32,
    /// The most memory, in bytes, the decoded image may take.
    pub max_alloc: u64,
}

impl DecodeLimits {
    /// Room for any real cover scan (the largest of 573 distinct covers in the test
    /// library is 6,000 × 6,000), while keeping one decode under 256 MiB.
    pub const DEFAULT: Self = Self {
        max_side: 8192,
        max_alloc: 256 * 1024 * 1024,
    };

    fn to_image(self) -> Limits {
        let mut limits = Limits::default();
        limits.max_image_width = Some(self.max_side);
        limits.max_image_height = Some(self.max_side);
        limits.max_alloc = Some(self.max_alloc);
        limits
    }
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a picture couldn't be decoded or encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtError {
    /// Not a JPEG, PNG, WebP, GIF or BMP image.
    Unsupported,
    /// The image is bigger than the [`DecodeLimits`] allow. The dimensions are from its
    /// header, when it could be read.
    TooLarge {
        /// Width and height in pixels.
        dimensions: Option<(u32, u32)>,
    },
    /// The image data is damaged or truncated.
    Corrupt(String),
    /// Encoding the result failed.
    Encode(String),
}

impl fmt::Display for ArtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("not a JPEG, PNG, WebP, GIF or BMP image"),
            Self::TooLarge {
                dimensions: Some((w, h)),
            } => write!(f, "the image is too large to decode ({w} × {h})"),
            Self::TooLarge { dimensions: None } => f.write_str("the image is too large to decode"),
            Self::Corrupt(reason) => write!(f, "the image is damaged: {reason}"),
            Self::Encode(reason) => write!(f, "couldn't encode the image: {reason}"),
        }
    }
}

impl std::error::Error for ArtError {}

/// A decoded picture, the right way up.
#[derive(Debug, Clone)]
pub struct Artwork {
    image: DynamicImage,
}

impl Artwork {
    /// Decode an image under [`DecodeLimits::DEFAULT`].
    ///
    /// # Errors
    /// See [`Artwork::decode_with`].
    pub fn decode(data: &[u8]) -> Result<Self, ArtError> {
        Self::decode_with(data, DecodeLimits::DEFAULT)
    }

    /// Decode an image, refusing one that would exceed `limits`. A JPEG or WebP with an
    /// EXIF orientation is turned the way it's meant to be shown.
    ///
    /// # Errors
    /// [`ArtError::Unsupported`] for an image format we don't decode,
    /// [`ArtError::TooLarge`] past the limits, [`ArtError::Corrupt`] for bad data.
    pub fn decode_with(data: &[u8], limits: DecodeLimits) -> Result<Self, ArtError> {
        let format = match sniff_mime(data).ok_or(ArtError::Unsupported)? {
            "image/jpeg" => ImageFormat::Jpeg,
            "image/png" => ImageFormat::Png,
            "image/webp" => ImageFormat::WebP,
            "image/gif" => ImageFormat::Gif,
            _ => ImageFormat::Bmp,
        };
        let too_large = || ArtError::TooLarge {
            dimensions: image_dimensions(data),
        };
        let convert = |error: ImageError| match error {
            ImageError::Limits(_) => too_large(),
            ImageError::Unsupported(_) => ArtError::Unsupported,
            other => ArtError::Corrupt(other.to_string()),
        };
        let mut reader = ImageReader::with_format(Cursor::new(data), format);
        reader.limits(limits.to_image());
        // `into_decoder` checks the dimensions but, unlike `ImageReader::decode`, not the
        // size of the output buffer, so reserve that here.
        let mut decoder = reader.into_decoder().map_err(convert)?;
        limits
            .to_image()
            .reserve(decoder.total_bytes())
            .map_err(convert)?;
        let orientation = decoder.orientation().map_err(convert)?;
        let mut image = DynamicImage::from_decoder(decoder).map_err(convert)?;
        image.apply_orientation(orientation);
        Ok(Self { image })
    }

    /// Width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    /// Height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.image.height()
    }

    /// A small copy for lists and previews, fitting within `size` × `size` pixels with its
    /// aspect ratio kept. Never larger than the image itself.
    #[must_use]
    pub fn thumbnail(&self, size: u32) -> Thumbnail {
        let size = size.max(1);
        let small = if self.width() <= size && self.height() <= size {
            self.image.to_rgba8()
        } else {
            self.image.thumbnail(size, size).into_rgba8()
        };
        Thumbnail {
            width: small.width(),
            height: small.height(),
            rgba: small.into_raw(),
        }
    }

    /// The image as a baseline JPEG at `quality` (1–100), scaled down first so neither side
    /// exceeds `max_side`. Transparency is flattened onto white, as JPEG has none.
    ///
    /// # Errors
    /// [`ArtError::Encode`] if encoding fails.
    pub fn to_jpeg(&self, max_side: Option<u32>, quality: u8) -> Result<Vec<u8>, ArtError> {
        let image = match max_side {
            Some(side) if self.width() > side || self.height() > side => {
                &self.image.resize(side, side, FilterType::Lanczos3)
            }
            _ => &self.image,
        };
        let rgb = flatten(image);
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100))
            .encode_image(&rgb)
            .map_err(|e| ArtError::Encode(e.to_string()))?;
        Ok(out)
    }
}

/// RGB with any transparency composited onto white.
fn flatten(image: &DynamicImage) -> RgbImage {
    if !image.has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [red, green, blue, alpha] = rgba.get_pixel(x, y).0;
        let alpha = u16::from(alpha);
        let over_white = |channel: u8| {
            // c·a + 255·(255 − a), divided by 255 with rounding; always ≤ 255.
            let mixed = (u16::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255;
            u8::try_from(mixed).unwrap_or(u8::MAX)
        };
        image::Rgb([over_white(red), over_white(green), over_white(blue)])
    })
}

/// A decoded thumbnail: `width` × `height` pixels, 4 bytes each (red, green, blue, alpha;
/// not premultiplied), row by row from the top.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumbnail {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The pixels.
    pub rgba: Vec<u8>,
}

impl fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Thumbnail")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// How to prepare a picture before embedding it or writing it as a folder image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fit {
    /// The longest side allowed, in pixels; `None` keeps the size.
    pub max_side: Option<u32>,
    /// Keep PNG as PNG. Otherwise only JPEG is kept, and everything else becomes JPEG.
    pub keep_png: bool,
    /// The JPEG quality (1–100) used when a picture has to be re-encoded.
    pub quality: u8,
}

impl Fit {
    /// For embedding: JPEG and PNG kept at any size, anything else (WebP, GIF, BMP, which
    /// many players can't show) converted to JPEG.
    pub const EMBED: Self = Self {
        max_side: None,
        keep_png: true,
        quality: 90,
    };

    /// For a folder `cover.jpg`: always JPEG.
    pub const FOLDER: Self = Self {
        max_side: None,
        keep_png: false,
        quality: 90,
    };

    /// The same, with no side longer than `side` pixels.
    #[must_use]
    pub const fn max_side(self, side: u32) -> Self {
        Self {
            max_side: Some(side),
            ..self
        }
    }
}

impl Picture {
    /// Decode this picture under [`DecodeLimits::DEFAULT`].
    ///
    /// # Errors
    /// As for [`Artwork::decode`].
    pub fn decode(&self) -> Result<Artwork, ArtError> {
        Artwork::decode(self.data())
    }

    /// This picture made to `fit`. It's always decoded first, so damaged images and ones
    /// past the [`DecodeLimits`] are refused. One already in an allowed format and small
    /// enough comes back unchanged, bytes and all, so it isn't degraded by re-encoding.
    /// Otherwise it's re-encoded as JPEG (scaled down if needed), keeping the description.
    ///
    /// # Errors
    /// As for [`Artwork::decode`], or [`ArtError::Encode`].
    pub fn fitted(&self, fit: Fit) -> Result<Picture, ArtError> {
        let art = self.decode()?;
        let small_enough = fit
            .max_side
            .is_none_or(|side| art.width() <= side && art.height() <= side);
        let kept_format = match sniff_mime(self.data()) {
            Some("image/jpeg") => true,
            Some("image/png") => fit.keep_png,
            _ => false,
        };
        if small_enough && kept_format {
            // The stored MIME type may be empty or nonstandard ("image/jpg"); use the one
            // the content says.
            return Ok(Picture::from_file(
                sniff_mime(self.data()).unwrap_or_default().to_owned(),
                self.description().to_owned(),
                self.shared_data(),
            ));
        }
        let jpeg = art.to_jpeg(fit.max_side, fit.quality)?;
        Picture::new("image/jpeg", self.description(), jpeg)
            .map_err(|e| ArtError::Encode(e.to_string()))
    }
}

/// `picture` as the content of an image file named with `extension` (`jpg`, `jpeg`, `png`
/// or `webp`, any case): its own bytes if it's already in that format, else re-encoded
/// (JPEG via [`Fit::FOLDER`], WebP lossless). Always decoded first, so damaged images
/// are refused.
pub(crate) fn for_extension(picture: &Picture, extension: &str) -> Result<Picture, ArtError> {
    let (mime, format) = match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => return picture.fitted(Fit::FOLDER),
        "png" => ("image/png", ImageFormat::Png),
        "webp" => ("image/webp", ImageFormat::WebP),
        _ => return Err(ArtError::Unsupported),
    };
    let art = picture.decode()?;
    if sniff_mime(picture.data()) == Some(mime) {
        return Ok(Picture::from_file(
            mime.to_owned(),
            picture.description().to_owned(),
            picture.shared_data(),
        ));
    }
    // The WebP encoder takes 8-bit RGB(A) only.
    let image = if format == ImageFormat::WebP {
        DynamicImage::ImageRgba8(art.image.to_rgba8())
    } else {
        art.image
    };
    let mut out = Cursor::new(Vec::new());
    image
        .write_to(&mut out, format)
        .map_err(|e| ArtError::Encode(e.to_string()))?;
    Picture::new(mime, picture.description(), out.into_inner())
        .map_err(|e| ArtError::Encode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, Rgba, RgbaImage};

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    /// Left half red, right half blue, so orientation and scaling are visible.
    fn halves(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgba8(RgbaImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        }))
    }

    #[test]
    fn decodes_every_format_we_sniff() {
        let image = halves(40, 20);
        for format in [
            ImageFormat::Jpeg,
            ImageFormat::Png,
            ImageFormat::WebP,
            ImageFormat::Gif,
            ImageFormat::Bmp,
        ] {
            let art = Artwork::decode(&encode(&image, format)).unwrap();
            assert_eq!((art.width(), art.height()), (40, 20), "{format:?}");
        }
        assert_eq!(
            Artwork::decode(b"not an image").unwrap_err(),
            ArtError::Unsupported
        );
    }

    #[test]
    fn damaged_images_are_errors_not_panics() {
        let png = encode(&halves(64, 64), ImageFormat::Png);
        for cut in [9, 20, 40, png.len() / 2, png.len() - 13] {
            assert!(
                matches!(Artwork::decode(&png[..cut]), Err(ArtError::Corrupt(_))),
                "cut at {cut}"
            );
        }
        let mut jpeg = encode(&halves(64, 64), ImageFormat::Jpeg);
        jpeg.truncate(jpeg.len() / 3);
        // zune-jpeg fills a truncated scan with grey rather than failing: fine, as long
        // as it doesn't panic.
        let _ = Artwork::decode(&jpeg);
    }

    #[test]
    fn limits_refuse_oversized_images_before_allocating() {
        let png = encode(&halves(300, 200), ImageFormat::Png);
        let small = DecodeLimits {
            max_side: 256,
            ..DecodeLimits::DEFAULT
        };
        assert_eq!(
            Artwork::decode_with(&png, small).unwrap_err(),
            ArtError::TooLarge {
                dimensions: Some((300, 200))
            }
        );
        let tight = DecodeLimits {
            max_alloc: 300 * 200 * 4 - 1,
            ..DecodeLimits::DEFAULT
        };
        assert!(matches!(
            Artwork::decode_with(&png, tight),
            Err(ArtError::TooLarge { .. })
        ));

        // A bomb: a valid PNG header declaring 60,000 × 60,000 pixels (14 GB of RGBA)
        // with almost no data. Refused from the header alone.
        let mut bomb = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bomb)
            .write_image(&[0; 4], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        bomb[16..20].copy_from_slice(&60_000_u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&60_000_u32.to_be_bytes());
        let crc = crc32(&bomb[12..29]);
        bomb[29..33].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(
            Artwork::decode(&bomb).unwrap_err(),
            ArtError::TooLarge {
                dimensions: Some((60_000, 60_000))
            }
        );
    }

    /// The PNG chunk CRC (ISO 3309), so the bomb's header is otherwise valid.
    fn crc32(data: &[u8]) -> u32 {
        !data.iter().fold(!0_u32, |crc, &byte| {
            (0..8).fold(crc ^ u32::from(byte), |c, _| {
                if c & 1 == 1 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                }
            })
        })
    }

    #[test]
    fn thumbnails_fit_and_keep_the_aspect_ratio() {
        let art = Artwork::decode(&encode(&halves(400, 200), ImageFormat::Png)).unwrap();
        let thumb = art.thumbnail(32);
        assert_eq!((thumb.width, thumb.height), (32, 16));
        assert_eq!(thumb.rgba.len(), 32 * 16 * 4);
        assert_eq!(&thumb.rgba[..4], &[255, 0, 0, 255]); // top left is red
        // Never enlarged.
        let thumb = art.thumbnail(1000);
        assert_eq!((thumb.width, thumb.height), (400, 200));
    }

    #[test]
    fn jpeg_output_scales_down_and_flattens_transparency() {
        let mut image = halves(200, 100).into_rgba8();
        image.put_pixel(0, 0, Rgba([0, 0, 0, 0])); // transparent black
        let art =
            Artwork::decode(&encode(&DynamicImage::ImageRgba8(image), ImageFormat::Png)).unwrap();
        let jpeg = art.to_jpeg(Some(50), 90).unwrap();
        assert_eq!(image_dimensions(&jpeg), Some((50, 25)));
        let full = Artwork::decode(&art.to_jpeg(None, 95).unwrap()).unwrap();
        assert_eq!((full.width(), full.height()), (200, 100));
        let corner = full.image.to_rgb8().get_pixel(0, 0).0;
        assert!(
            corner.iter().all(|&c| c > 200),
            "white, not black: {corner:?}"
        );
    }

    #[test]
    fn exif_orientation_is_applied() {
        // A 40 × 20 JPEG tagged "rotate 90° clockwise" (orientation 6) is shown 20 × 40,
        // red on top.
        let jpeg = encode(&halves(40, 20), ImageFormat::Jpeg);
        let exif: &[u8] = &[
            b'E', b'x', b'i', b'f', 0, 0, // APP1 identifier
            b'M', b'M', 0, 42, 0, 0, 0, 8, // big-endian TIFF header, IFD at 8
            0, 1, // one entry
            0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 6, 0, 0, // Orientation, SHORT, 1, value 6
            0, 0, 0, 0, // no next IFD
        ];
        let mut tagged = jpeg[..2].to_vec(); // SOI
        tagged.extend_from_slice(&[0xff, 0xe1]);
        tagged.extend_from_slice(&u16::try_from(exif.len() + 2).unwrap().to_be_bytes());
        tagged.extend_from_slice(exif);
        tagged.extend_from_slice(&jpeg[2..]);
        let art = Artwork::decode(&tagged).unwrap();
        assert_eq!((art.width(), art.height()), (20, 40));
        let top = art.image.to_rgb8().get_pixel(10, 2).0;
        assert!(top[0] > 200 && top[2] < 60, "red on top: {top:?}");
    }

    #[test]
    fn fitting_keeps_what_already_fits() {
        let png = encode(&halves(300, 300), ImageFormat::Png);
        let picture = Picture::new("", "cover", png.clone()).unwrap();

        // PNG within size: kept byte for byte, MIME type taken from the content.
        let kept = picture.fitted(Fit::EMBED).unwrap();
        assert_eq!((kept.data(), kept.mime()), (&png[..], "image/png"));

        // Too big, or PNG where only JPEG will do: re-encoded.
        let shrunk = picture.fitted(Fit::EMBED.max_side(100)).unwrap();
        assert_eq!(shrunk.mime(), "image/jpeg");
        assert_eq!(shrunk.description(), "cover");
        assert_eq!(shrunk.dimensions(), Some((100, 100)));
        let folder = picture.fitted(Fit::FOLDER).unwrap();
        assert_eq!(
            (folder.mime(), folder.dimensions()),
            ("image/jpeg", Some((300, 300)))
        );

        // A JPEG stays as it is.
        let jpeg = Picture::from_image("", encode(&halves(80, 80), ImageFormat::Jpeg)).unwrap();
        assert_eq!(jpeg.fitted(Fit::FOLDER).unwrap(), jpeg);

        // WebP is converted, and damaged data refused.
        let webp = Picture::from_image("", encode(&halves(80, 80), ImageFormat::WebP)).unwrap();
        assert_eq!(webp.fitted(Fit::EMBED).unwrap().mime(), "image/jpeg");
        let broken = Picture::new("image/png", "", &png[..png.len() / 2]).unwrap();
        assert!(matches!(
            broken.fitted(Fit::EMBED),
            Err(ArtError::Corrupt(_))
        ));
    }

    #[test]
    fn folder_images_match_their_extension() {
        let jpeg = Picture::from_image("", encode(&halves(60, 40), ImageFormat::Jpeg)).unwrap();
        assert_eq!(for_extension(&jpeg, "JPG").unwrap(), jpeg, "kept as is");
        let png = for_extension(&jpeg, "png").unwrap();
        assert_eq!(
            (png.mime(), png.dimensions()),
            ("image/png", Some((60, 40)))
        );
        assert_eq!(for_extension(&png, "png").unwrap().data(), png.data());
        let webp = for_extension(&jpeg, "webp").unwrap();
        assert_eq!(
            (webp.mime(), webp.dimensions()),
            ("image/webp", Some((60, 40)))
        );
        assert_eq!(for_extension(&png, "jpeg").unwrap().mime(), "image/jpeg");
        assert_eq!(for_extension(&png, "gif"), Err(ArtError::Unsupported));
    }
}
