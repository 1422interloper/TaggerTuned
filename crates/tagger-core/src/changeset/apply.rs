//! Writing a reviewed preview to disk.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use super::journal::BatchWriter;
use super::{BatchId, FileDiff, Journal, JournalError, Preview};
use crate::store::{TagError, TagStore, WriteNote};
use crate::tags::{TagEdits, TagKey};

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
    /// Whether the caller cancelled part-way ([`apply_with_progress`]). Files already
    /// written stay written, and are in the journal.
    pub cancelled: bool,
}

/// Reported after each file by [`apply_with_progress`].
#[derive(Debug)]
pub struct Progress<'a> {
    /// Files handled so far, including this one.
    pub done: usize,
    /// Files with changes in the preview.
    pub total: usize,
    /// The file just handled.
    pub path: &'a Path,
    /// What happened to it.
    pub outcome: &'a FileOutcome,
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
        /// The fields and custom tags that no longer match the preview's "before" values.
        keys: Vec<TagKey>,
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
    apply_with_progress(preview, store, journal, options, |_| {
        ControlFlow::Continue(())
    })
}

/// [`apply`], calling `progress` after each file. Returning [`ControlFlow::Break`] stops
/// before the next file (a cancel button).
pub fn apply_with_progress(
    preview: &Preview,
    store: &impl TagStore,
    journal: &Journal,
    options: &ApplyOptions,
    mut progress: impl FnMut(Progress<'_>) -> ControlFlow<()>,
) -> ApplyReport {
    let mut report = ApplyReport::default();
    let mut batch: Option<BatchWriter> = None;
    let total = preview.diffs().count();
    for (i, diff) in preview.diffs().enumerate() {
        let outcome = match apply_file(diff, store, journal, options, &mut batch) {
            Ok(outcome) => outcome,
            Err(error) => {
                report.stopped = Some(error);
                break;
            }
        };
        let flow = progress(Progress {
            done: i + 1,
            total,
            path: &diff.path,
            outcome: &outcome,
        });
        report.files.push((diff.path.clone(), outcome));
        if flow.is_break() && i + 1 < total {
            report.cancelled = true;
            break;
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
    let stale: Vec<TagKey> = diff
        .fields
        .iter()
        .filter(|d| current.values(&d.key) != d.before)
        .map(|d| d.key.clone())
        .collect();
    if !stale.is_empty() {
        return Ok(FileOutcome::Conflict { keys: stale });
    }

    let writer = match batch {
        Some(writer) => writer,
        None => batch.insert(journal.begin(options.label.as_deref(), options.undoes.as_ref())?),
    };
    writer.before(path, &current, &diff.fields)?;

    let mut edits = TagEdits::new();
    for d in &diff.fields {
        edits.insert_key(d.key.clone(), d.after.clone());
    }
    match store.write_atomic(path, &edits, options.preserve_mtime) {
        Ok(outcome) => {
            // If the file can't be read back, the journal keeps only the intended changes,
            // which is what undo falls back to.
            if let Ok(after) = store.read(path) {
                writer.after(path, &after)?;
            }
            Ok(FileOutcome::Applied {
                notes: outcome.notes,
            })
        }
        Err(error) => Ok(FileOutcome::Failed(error)),
    }
}
