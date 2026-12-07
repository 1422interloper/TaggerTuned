//! Changesets: the only way tags are written to disk.
//!
//! Every change, whether typed in the editor, proposed by the assistant or built from a
//! MusicBrainz release, is collected in a [`Changeset`] first. Nothing touches a file until
//! the changeset has been previewed and the preview applied:
//!
//! 1. [`Changeset::preview`] reads each file and returns a [`Preview`]: per file, per
//!    field, the current values and the proposed ones. No-op changes drop out here.
//! 2. A person reviews the preview, rejecting any change they don't want
//!    ([`Preview::reject`]).
//! 3. [`apply`] writes exactly what the preview shows. Each file is re-read first, and if
//!    a field it touches has changed since the preview, the file is skipped as a conflict
//!    rather than overwritten. Writes are crash-safe ([`TagStore::write_atomic`]) and
//!    recorded in a [`Journal`] before they happen.
//! 4. [`Journal::undo_plan`] turns a past batch back into a changeset that restores the
//!    old values, which goes through the same preview and apply steps. Pictures a batch
//!    replaced or removed are kept in the journal's picture store, so they come back too.
//!
//! [`TagStore::write_atomic`]: crate::store::TagStore::write_atomic

mod apply;
mod journal;
mod pictures;
mod preview;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use apply::{ApplyOptions, ApplyReport, FileOutcome, Progress, apply, apply_with_progress};
pub use journal::{
    BatchId, BatchSummary, InvalidBatchId, Journal, JournalError, PruneSummary, UndoPlan,
};
pub use preview::{FieldDiff, FileDiff, FilePreview, PictureDiff, Preview};

use crate::picture::{Picture, PictureKind};
use crate::store::TagStore;
use crate::tags::{TagEdits, TagKey};

/// Where a proposed change came from. Shown in the review so a person can tell their own
/// edits from suggestions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Source {
    /// Typed by the user (editor, CLI).
    Manual,
    /// Built from MusicBrainz data.
    MusicBrainz,
    /// Proposed by the AI assistant.
    Assistant,
    /// Restores values from an earlier batch ([`Journal::undo_plan`]).
    Undo,
}

/// One proposed change to one field: new values, or none to remove the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// The new values. Empty means "remove the field".
    pub values: Vec<String>,
    /// Who proposed it.
    pub source: Source,
}

/// One proposed change to the pictures of one kind: new pictures, or none to remove them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureChange {
    /// The new pictures, in order. Empty means "remove every picture of this kind".
    pub pictures: Vec<Picture>,
    /// Who proposed it.
    pub source: Source,
}

/// The proposals for one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Proposals {
    fields: BTreeMap<TagKey, Change>,
    pictures: BTreeMap<PictureKind, PictureChange>,
}

impl Proposals {
    fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.pictures.is_empty()
    }

    fn len(&self) -> usize {
        self.fields.len() + self.pictures.len()
    }
}

/// Proposed changes to many files, not yet checked against them. A later proposal for the
/// same file and field (or picture kind) replaces an earlier one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changeset {
    files: BTreeMap<PathBuf, Proposals>,
}

impl Changeset {
    /// An empty changeset.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Propose new values for a field or custom tag. An empty list proposes removing it.
    pub fn set<I, S>(
        &mut self,
        path: impl Into<PathBuf>,
        key: impl Into<TagKey>,
        values: I,
        source: Source,
    ) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let values = values.into_iter().map(Into::into).collect();
        self.files
            .entry(path.into())
            .or_default()
            .fields
            .insert(key.into(), Change { values, source });
        self
    }

    /// Propose removing a field or custom tag.
    pub fn remove(
        &mut self,
        path: impl Into<PathBuf>,
        key: impl Into<TagKey>,
        source: Source,
    ) -> &mut Self {
        self.set(path, key, Vec::<String>::new(), source)
    }

    /// Propose replacing every picture of one kind, e.g. the front cover. An empty list
    /// proposes removing them. Pictures share their bytes, so proposing one cover for a
    /// whole album holds it once.
    pub fn set_pictures(
        &mut self,
        path: impl Into<PathBuf>,
        kind: PictureKind,
        pictures: Vec<Picture>,
        source: Source,
    ) -> &mut Self {
        self.files
            .entry(path.into())
            .or_default()
            .pictures
            .insert(kind, PictureChange { pictures, source });
        self
    }

    /// Propose removing every picture of one kind.
    pub fn remove_pictures(
        &mut self,
        path: impl Into<PathBuf>,
        kind: PictureKind,
        source: Source,
    ) -> &mut Self {
        self.set_pictures(path, kind, Vec::new(), source)
    }

    /// Propose a new cover for a file (`None` to remove it), as the editor's front-cover
    /// slot does: it sets the front cover and, when the cover shown was an untyped picture
    /// ([`FileTags::cover`]), also removes that picture, so the file isn't left with the old
    /// cover beside the new one. Pictures of other kinds are left alone.
    ///
    /// [`FileTags::cover`]: crate::store::FileTags::cover
    pub fn set_cover(
        &mut self,
        path: impl Into<PathBuf>,
        current: &crate::store::FileTags,
        cover: Option<Picture>,
        source: Source,
    ) -> &mut Self {
        let path = path.into();
        let untyped = current
            .cover()
            .is_some_and(|c| c.kind == PictureKind::Other);
        if untyped {
            self.remove_pictures(path.clone(), PictureKind::Other, source);
        }
        self.set_pictures(
            path,
            PictureKind::FrontCover,
            cover.into_iter().collect(),
            source,
        )
    }

    /// Drop the proposal for one field or custom tag. Returns whether there was one.
    pub fn discard(&mut self, path: &Path, key: impl Into<TagKey>) -> bool {
        self.discard_where(path, |p| p.fields.remove(&key.into()).is_some())
    }

    /// Drop the proposal for one picture kind. Returns whether there was one.
    pub fn discard_pictures(&mut self, path: &Path, kind: PictureKind) -> bool {
        self.discard_where(path, |p| p.pictures.remove(&kind).is_some())
    }

    fn discard_where(&mut self, path: &Path, remove: impl FnOnce(&mut Proposals) -> bool) -> bool {
        let Some(proposals) = self.files.get_mut(path) else {
            return false;
        };
        let found = remove(proposals);
        if proposals.is_empty() {
            self.files.remove(path);
        }
        found
    }

    /// Drop every proposal for a file. Returns whether there were any.
    pub fn discard_file(&mut self, path: &Path) -> bool {
        self.files.remove(path).is_some()
    }

    /// Add every proposal from `other`, replacing ours where both touch the same field or
    /// picture kind.
    pub fn merge(&mut self, other: Changeset) {
        for (path, theirs) in other.files {
            let ours = self.files.entry(path).or_default();
            ours.fields.extend(theirs.fields);
            ours.pictures.extend(theirs.pictures);
        }
    }

    /// Whether nothing is proposed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Number of files with proposals.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Number of field and picture changes across all files.
    #[must_use]
    pub fn change_count(&self) -> usize {
        self.files.values().map(Proposals::len).sum()
    }

    /// The field proposals, by file then field (canonical fields first, then custom tags).
    /// Files with only picture proposals yield nothing.
    pub fn iter(&self) -> impl Iterator<Item = (&Path, impl Iterator<Item = (&TagKey, &Change)>)> {
        self.files
            .iter()
            .map(|(path, p)| (path.as_path(), p.fields.iter()))
    }

    /// The picture proposals, by file then kind.
    pub fn pictures(
        &self,
    ) -> impl Iterator<Item = (&Path, impl Iterator<Item = (PictureKind, &PictureChange)>)> {
        self.files
            .iter()
            .map(|(path, p)| (path.as_path(), p.pictures.iter().map(|(k, c)| (*k, c))))
    }

    /// The proposals for one file as edits, unvalidated.
    #[must_use]
    pub fn edits(&self, path: &Path) -> Option<TagEdits> {
        let proposals = self.files.get(path)?;
        let mut edits = TagEdits::new();
        for (key, change) in &proposals.fields {
            edits.insert_key(key.clone(), change.values.clone());
        }
        for (kind, change) in &proposals.pictures {
            edits.insert_pictures(*kind, change.pictures.clone());
        }
        Some(edits)
    }

    /// Read every file and compare the proposals with its current tags. See [`Preview`].
    #[must_use]
    pub fn preview(&self, store: &impl TagStore) -> Preview {
        preview::build(self, store)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::Field;

    #[test]
    fn later_proposals_replace_earlier_ones() {
        let mut changes = Changeset::new();
        changes
            .set("/a.flac", Field::Album, ["One"], Source::Manual)
            .set("/a.flac", Field::Album, ["Two"], Source::Assistant)
            .remove("/a.flac", Field::Comment, Source::Manual)
            .set("/b.flac", Field::Title, ["T"], Source::Manual);
        assert_eq!(changes.file_count(), 2);
        assert_eq!(changes.change_count(), 3);
        let edits = changes.edits(Path::new("/a.flac")).unwrap();
        assert_eq!(edits.get(Field::Album), Some(&["Two".to_owned()][..]));
        assert_eq!(edits.get(Field::Comment), Some(&[][..]));

        let mut other = Changeset::new();
        other.set("/b.flac", Field::Title, ["U"], Source::MusicBrainz);
        changes.merge(other);
        let edits = changes.edits(Path::new("/b.flac")).unwrap();
        assert_eq!(edits.get(Field::Title), Some(&["U".to_owned()][..]));
    }

    #[test]
    fn discarding_the_last_field_drops_the_file() {
        let mut changes = Changeset::new();
        changes.set("/a.flac", Field::Album, ["A"], Source::Manual);
        assert!(!changes.discard(Path::new("/a.flac"), Field::Title));
        assert!(changes.discard(Path::new("/a.flac"), Field::Album));
        assert!(changes.is_empty());
        assert!(!changes.discard_file(Path::new("/a.flac")));
    }
}
