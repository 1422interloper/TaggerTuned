//! Core library for TaggerTuned.
//!
//! This crate owns the canonical tag model (MusicBrainz Picard's field names and keys),
//! reading and writing tags, library scanning, library checks and changesets. A changeset
//! is the only path that writes to disk.
//!
//! It deliberately has no GUI and no network dependencies, so it builds and tests on
//! any host.
//!
//! # Tag model
//!
//! - [`Field`]: every canonical field, with the keys it's read from and written to.
//! - [`TagSet`]: one file's values by field; [`TagEdits`]: validated changes to them.
//! - [`CustomKey`]: a tag outside the canonical fields; [`TagKey`]: either kind.
//! - [`PartialDate`] and [`Mbid`]: typed views of date and MusicBrainz ID values.
//! - [`store`]: reading and writing files ([`store::LoftyStore`]).
//! - [`changeset`]: proposals, review, crash-safe apply and undo. The only write path
//!   the apps use.
//! - [`Picture`] and [`Artwork`]: embedded art, and decoding it safely for thumbnails or
//!   to shrink or convert it ([`Fit`]).
//! - [`library`]: scanning a folder into an in-memory index of tracks and albums.
//! - [`naming`]: file names from tags and tags from file names, by template.

mod artwork;
pub mod changeset;
mod date;
mod encoding;
mod field;
pub mod library;
mod mbid;
pub mod naming;
mod picture;
pub mod store;
mod tags;

pub use artwork::{ArtError, Artwork, DecodeLimits, Fit, Thumbnail};
pub use date::{InvalidDate, PartialDate};
pub use field::{Field, FieldKind, UnknownField};
pub use mbid::{InvalidMbid, Mbid};
pub use picture::{
    IMAGE_HEADER_LEN, InvalidPicture, MAX_PICTURE_SIZE, Picture, PictureHash, PictureInfo,
    PictureKind, PictureRef, image_dimensions, sniff_mime,
};
pub use tags::{CustomKey, InvalidCustomKey, InvalidValue, TagEdits, TagKey, TagSet};

/// Version of the core library, taken from the workspace version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_set() {
        assert!(!VERSION.is_empty());
    }
}
