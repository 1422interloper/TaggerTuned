//! Writing a reviewed preview to disk.

use std::path::PathBuf;

use super::journal::BatchWriter;
use super::{BatchId, FileDiff, Journal, JournalError, Preview};
use crate::field::Field;
use crate::store::{TagError, TagStore, WriteNote};
use crate::tags::TagEdits;

/// How to apply a preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOptions {
    /// Keep each file's modification time.
    pub preserve_mtime: bool,
    /// A description for the journal, e.g. "Assistant: fix album X".
    pub label: Option<String>,
    /// Set when applying an [`super::UndoPlan`]: the batch being undone, which is then
    /// marked as undone.
    pub undoes: Option<BatchId>,
}

/// What happened when a preview was applied.
#[derive(Debug, Default)]
pub struct ApplyReport {
    /// The journal batch, if any file was written.
    pub batch: Option<BatchId>,
    /// Each file in the preview that had changes, in order.
    pub files: Vec<(PathBuf, FileOutcome)>,
    /// Set if the journal couldn't be written. Applying stopped there: files after the
    /// failure were left alone, because they couldn't have been undone.
    pub stopped: Option<JournalError>,
}

/// What happened to one file.
#[derive(Debug)]
#[non_exhaustive]
pub enum FileOutcome {
    /// Written.
    Applied {
        /// Anything worth telling the user about the write.
        notes: Vec<WriteNote>,
    },
    /// Not written: these fields changed since the preview was made, so applying would
    /// overwrite newer values. Preview again to see the current state.
    Conflict {
        /// The fields that no longer match the preview's "before" values.
        fields: Vec<Field>,
    },
    /// Not written.
    Failed(TagError),
}

impl ApplyReport {
    /// Number of files written.
    #[must_use]
    pub fn applied(&self) -> usize {
        self.count(|o| matches!(o, FileOutcome::Applied { .. }))
    }

    /// Number of files skipped because they changed since the preview.
    #[must_use]
    pub fn conflicts(&self) -> usize {
        self.count(|o| matches!(o, FileOutcome::Conflict { .. }))
    }

    /// Number of files that failed.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.count(|o| matches!(o, FileOutcome::Failed(_)))
    }

    fn count(&self, f: impl Fn(&FileOutcome) -> bool) -> usize {
        self.files.iter().filter(|(_, o)| f(o)).count()
    }
}

/// Write the changes in `preview`, one file at a time.
///
/// For each file: re-read it and skip it as a [`FileOutcome::Conflict`] if any field it
/// touches no longer holds the value the preview showed; record its current tags in the
/// journal (flushed to disk); write it with [`TagStore::write_atomic`]; then record the
/// tags read back. Files are written one at a time, never in parallel: lofty holds a whole
/// WAV file in memory while writing it.
pub fn apply(
    preview: &Preview,
    store: &impl TagStore,
    journal: &Journal,
    options: &ApplyOptions,
) -> ApplyReport {
    let mut report = ApplyReport::default();
    let mut batch: Option<BatchWriter> = None;
    for diff in preview.diffs() {
        match apply_file(diff, store, journal, options, &mut batch) {
            Ok(outcome) => report.files.push((diff.path.clone(), outcome)),
            Err(error) => {
                report.stopped = Some(error);
                break;
            }
        }
    }
    report.batch = batch.map(|b| b.id().clone());
    if let (Some(undone), Some(by), None) = (&options.undoes, &report.batch, &report.stopped)
        && let Err(error) = journal.mark_undone(undone, by)
    {
        report.stopped = Some(error);
    }
    report
}

fn apply_file(
    diff: &FileDiff,
    store: &impl TagStore,
    journal: &Journal,
    options: &ApplyOptions,
    batch: &mut Option<BatchWriter>,
) -> Result<FileOutcome, JournalError> {
    let path = &diff.path;
    let current = match store.read(path) {
        Ok(current) if current.partial => return Ok(FileOutcome::Failed(TagError::partial(path))),
        Ok(current) => current,
        Err(error) => return Ok(FileOutcome::Failed(error)),
    };
    let stale: Vec<Field> = diff
        .fields
        .iter()
        .filter(|d| current.tags.get(d.field) != d.before)
        .map(|d| d.field)
        .collect();
    if !stale.is_empty() {
        return Ok(FileOutcome::Conflict { fields: stale });
    }

    let writer = match batch {
        Some(writer) => writer,
        None => batch.insert(journal.begin(options.label.as_deref(), options.undoes.as_ref())?),
    };
    writer.before(path, &current.tags, &diff.fields)?;

    let mut edits = TagEdits::new();
    for d in &diff.fields {
        edits.insert(d.field, d.after.clone());
    }
    match store.write_atomic(path, &edits, options.preserve_mtime) {
        Ok(outcome) => {
            // If the file can't be read back, the journal keeps only the intended changes,
            // which is what undo falls back to.
            if let Ok(after) = store.read(path) {
                writer.after(path, &after.tags)?;
            }
            Ok(FileOutcome::Applied {
                notes: outcome.notes,
            })
        }
        Err(error) => Ok(FileOutcome::Failed(error)),
    }
}
