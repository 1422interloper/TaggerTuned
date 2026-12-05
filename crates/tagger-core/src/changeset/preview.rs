//! What a changeset would do to each file, for review before anything is written.

use std::fmt;
use std::path::{Path, PathBuf};

use super::{Changeset, Source};
use crate::store::{TagError, TagStore};
use crate::tags::TagKey;

/// The reviewed form of a [`Changeset`]: for each file, the fields that would change, with
/// their current and new values. [`super::apply`] writes exactly this.
///
/// Values are shown normalised, as they would be written (dates as `YYYY-MM-DD`, MBIDs in
/// lower case…). Proposals that wouldn't change anything are left out.
#[derive(Debug, Default)]
pub struct Preview {
    files: Vec<FilePreview>,
}

/// One file in a [`Preview`].
#[derive(Debug)]
#[non_exhaustive]
pub enum FilePreview {
    /// Fields that would change.
    Changes(FileDiff),
    /// Every proposal already matches the file.
    Unchanged(PathBuf),
    /// The file can't be changed: unreadable, unsupported, only partly parsed, or a
    /// proposed value doesn't fit its field.
    Failed {
        /// The file.
        path: PathBuf,
        /// Why.
        error: TagError,
    },
}

impl FilePreview {
    /// The file this entry is about.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Changes(diff) => &diff.path,
            Self::Unchanged(path) | Self::Failed { path, .. } => path,
        }
    }
}

/// The changes to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff {
    /// The file.
    pub path: PathBuf,
    /// The fields that would change, in field order. Never empty.
    pub fields: Vec<FieldDiff>,
}

/// One field's (or custom tag's) change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDiff {
    /// The field or custom tag.
    pub key: TagKey,
    /// Its values when the preview was made. Empty if absent.
    pub before: Vec<String>,
    /// Its values after applying. Empty means the field is removed.
    pub after: Vec<String>,
    /// Who proposed the change.
    pub source: Source,
}

pub(super) fn build(changes: &Changeset, store: &impl TagStore) -> Preview {
    let mut files = Vec::with_capacity(changes.file_count());
    for (path, proposals) in &changes.files {
        files.push(preview_file(path, proposals, changes, store));
    }
    Preview { files }
}

fn preview_file(
    path: &Path,
    proposals: &std::collections::BTreeMap<TagKey, super::Change>,
    changes: &Changeset,
    store: &impl TagStore,
) -> FilePreview {
    let failed = |error| FilePreview::Failed {
        path: path.to_owned(),
        error,
    };
    let current = match store.read(path) {
        Ok(current) => current,
        Err(error) => return failed(error),
    };
    if current.partial {
        return failed(TagError::partial(path));
    }
    let edits = changes
        .edits(path)
        .expect("the path came from this changeset");
    let edits = match edits.validated() {
        Ok(edits) => edits,
        Err(invalid) => return failed(TagError::InvalidValue(invalid)),
    };

    let mut fields = Vec::new();
    for (key, change) in proposals {
        let before = current.values(key);
        let after = edits.get_key(key).unwrap_or_default().to_vec();
        if before != after {
            fields.push(FieldDiff {
                key: key.clone(),
                before,
                after,
                source: change.source,
            });
        }
    }
    if fields.is_empty() {
        FilePreview::Unchanged(path.to_owned())
    } else {
        FilePreview::Changes(FileDiff {
            path: path.to_owned(),
            fields,
        })
    }
}

impl Preview {
    /// Every file the changeset touched, in path order.
    #[must_use]
    pub fn files(&self) -> &[FilePreview] {
        &self.files
    }

    /// The files that would change.
    pub fn diffs(&self) -> impl Iterator<Item = &FileDiff> {
        self.files.iter().filter_map(|f| match f {
            FilePreview::Changes(diff) => Some(diff),
            _ => None,
        })
    }

    /// The files that can't be changed, and why.
    pub fn failures(&self) -> impl Iterator<Item = (&Path, &TagError)> {
        self.files.iter().filter_map(|f| match f {
            FilePreview::Failed { path, error } => Some((path.as_path(), error)),
            _ => None,
        })
    }

    /// Number of field changes that would be written.
    #[must_use]
    pub fn change_count(&self) -> usize {
        self.diffs().map(|d| d.fields.len()).sum()
    }

    /// Whether applying would write nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.diffs().next().is_none()
    }

    /// Reject one field's or custom tag's change. Returns whether there was one.
    pub fn reject(&mut self, path: &Path, key: impl Into<TagKey>) -> bool {
        let key = key.into();
        let mut found = false;
        self.retain(|p, diff| {
            let hit = p == path && diff.key == key;
            found |= hit;
            !hit
        });
        found
    }

    /// Reject every change to a file. Returns whether there were any.
    pub fn reject_file(&mut self, path: &Path) -> bool {
        let mut found = false;
        self.retain(|p, _| {
            let hit = p == path;
            found |= hit;
            !hit
        });
        found
    }

    /// Keep only the changes `keep` accepts, e.g. to reject everything from one source.
    /// A file left with no changes drops out of the preview.
    pub fn retain(&mut self, mut keep: impl FnMut(&Path, &FieldDiff) -> bool) {
        self.files.retain_mut(|file| match file {
            FilePreview::Changes(diff) => {
                let path = diff.path.clone();
                diff.fields.retain(|field| keep(&path, field));
                !diff.fields.is_empty()
            }
            _ => true,
        });
    }
}

/// "1 file", "2 files".
struct Count(usize, &'static str);

impl fmt::Display for Count {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = if self.0 == 1 { "" } else { "s" };
        write!(f, "{} {}{s}", self.0, self.1)
    }
}

struct Values<'a>(&'a [String], &'static str);

impl fmt::Display for Values<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str(self.1);
        }
        for (i, value) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            // Debug quoting makes stray whitespace and control characters visible.
            write!(f, "{value:?}")?;
        }
        Ok(())
    }
}

/// A plain-text diff, as the CLI prints for a dry run.
impl fmt::Display for Preview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut unchanged, mut failed) = (0, 0);
        for file in &self.files {
            match file {
                FilePreview::Changes(diff) => {
                    writeln!(f, "{}", diff.path.display())?;
                    for d in &diff.fields {
                        writeln!(
                            f,
                            "  {}: {} → {}",
                            d.key,
                            Values(&d.before, "(none)"),
                            Values(&d.after, "(removed)")
                        )?;
                    }
                }
                FilePreview::Unchanged(_) => unchanged += 1,
                FilePreview::Failed { error, .. } => {
                    failed += 1;
                    writeln!(f, "! {error}")?;
                }
            }
        }
        write!(
            f,
            "{} to {}",
            Count(self.change_count(), "change"),
            Count(self.diffs().count(), "file")
        )?;
        if unchanged > 0 {
            write!(f, ", {unchanged} already up to date")?;
        }
        if failed > 0 {
            write!(f, ", {failed} can't be changed")?;
        }
        writeln!(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::Field;
    use crate::store::{AudioFormat, FileTags, MemoryStore};
    use crate::tags::TagSet;

    fn store_with(path: &str, fields: &[(Field, &str)]) -> MemoryStore {
        let mut tags = TagSet::new();
        for (field, value) in fields {
            tags.set(*field, [*value]);
        }
        let store = MemoryStore::new();
        store.insert(
            path,
            FileTags {
                format: AudioFormat::Flac,
                containers: vec![],
                source: None,
                tags,
                unmapped: vec![],
                partial: false,
            },
        );
        store
    }

    #[test]
    fn shows_normalised_changes_and_drops_no_ops() {
        let store = store_with("/a.flac", &[(Field::Album, "Same"), (Field::Date, "2001")]);
        let mut changes = Changeset::new();
        changes
            .set("/a.flac", Field::Album, ["Same"], Source::Manual)
            .set("/a.flac", Field::Date, ["2001.02.03"], Source::MusicBrainz)
            .set("/a.flac", Field::Genre, ["Rock"], Source::Assistant);
        let preview = changes.preview(&store);
        let diff = preview.diffs().next().unwrap();
        assert_eq!(
            diff.fields,
            vec![
                FieldDiff {
                    key: Field::Genre.into(),
                    before: vec![],
                    after: vec!["Rock".into()],
                    source: Source::Assistant,
                },
                FieldDiff {
                    key: Field::Date.into(),
                    before: vec!["2001".into()],
                    after: vec!["2001-02-03".into()],
                    source: Source::MusicBrainz,
                },
            ]
        );
        assert_eq!(
            preview.to_string(),
            "/a.flac\n  genre: (none) → \"Rock\"\n  date: \"2001\" → \"2001-02-03\"\n\
             2 changes to 1 file\n"
        );
    }

    #[test]
    fn unreadable_files_and_bad_values_fail_without_stopping_the_rest() {
        let store = store_with("/a.flac", &[]);
        let mut changes = Changeset::new();
        changes
            .set("/a.flac", Field::Track, ["three"], Source::Manual)
            .set("/missing.flac", Field::Album, ["A"], Source::Manual);
        let preview = changes.preview(&store);
        assert!(preview.is_empty());
        let failures: Vec<_> = preview.failures().map(|(p, _)| p.to_owned()).collect();
        assert_eq!(failures, [Path::new("/a.flac"), Path::new("/missing.flac")]);
        assert!(
            preview
                .to_string()
                .ends_with("0 changes to 0 files, 2 can't be changed\n")
        );
    }

    #[test]
    fn rejecting_changes() {
        let store = store_with("/a.flac", &[]);
        let mut changes = Changeset::new();
        changes
            .set("/a.flac", Field::Album, ["A"], Source::Manual)
            .set("/a.flac", Field::Genre, ["G"], Source::Assistant)
            .set("/a.flac", Field::Title, ["T"], Source::Assistant);
        let mut preview = changes.preview(&store);
        assert!(preview.reject(Path::new("/a.flac"), Field::Title));
        assert!(!preview.reject(Path::new("/a.flac"), Field::Title));
        preview.retain(|_, d| d.source != Source::Assistant);
        assert_eq!(preview.change_count(), 1);
        assert!(preview.reject_file(Path::new("/a.flac")));
        assert!(preview.files().is_empty());
    }
}
