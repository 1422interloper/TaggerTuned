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
//!    old values, which goes through the same preview and apply steps.
//!
//! [`TagStore::write_atomic`]: crate::store::TagStore::write_atomic

mod apply;
mod journal;
mod preview;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use apply::{ApplyOptions, ApplyReport, FileOutcome, Progress, apply, apply_with_progress};
pub use journal::{BatchId, BatchSummary, InvalidBatchId, Journal, JournalError, UndoPlan};
pub use preview::{FieldDiff, FileDiff, FilePreview, Preview};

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

/// Proposed changes to many files, not yet checked against them. A later proposal for the
/// same file and field replaces an earlier one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changeset {
    files: BTreeMap<PathBuf, BTreeMap<TagKey, Change>>,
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

    /// Drop the proposal for one field or custom tag. Returns whether there was one.
    pub fn discard(&mut self, path: &Path, key: impl Into<TagKey>) -> bool {
        let Some(fields) = self.files.get_mut(path) else {
            return false;
        };
        let found = fields.remove(&key.into()).is_some();
        if fields.is_empty() {
            self.files.remove(path);
        }
        found
    }

    /// Drop every proposal for a file. Returns whether there were any.
    pub fn discard_file(&mut self, path: &Path) -> bool {
        self.files.remove(path).is_some()
    }

    /// Add every proposal from `other`, replacing ours where both touch the same field.
    pub fn merge(&mut self, other: Changeset) {
        for (path, fields) in other.files {
            self.files.entry(path).or_default().extend(fields);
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

    /// Number of field changes across all files.
    #[must_use]
    pub fn change_count(&self) -> usize {
        self.files.values().map(BTreeMap::len).sum()
    }

    /// The proposals, by file then field (canonical fields first, then custom tags).
    pub fn iter(&self) -> impl Iterator<Item = (&Path, impl Iterator<Item = (&TagKey, &Change)>)> {
        self.files
            .iter()
            .map(|(path, fields)| (path.as_path(), fields.iter()))
    }

    /// The proposals for one file as edits, unvalidated.
    #[must_use]
    pub fn edits(&self, path: &Path) -> Option<TagEdits> {
        let fields = self.files.get(path)?;
        let mut edits = TagEdits::new();
        for (key, change) in fields {
            edits.insert_key(key.clone(), change.values.clone());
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
