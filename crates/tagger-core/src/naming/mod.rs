//! Naming files from their tags, and reading tags from their names, with a [`Template`]
//! such as `%albumartist%/%album%/%track% %title%`.
//!
//! - [`tags_from_names`] reads each file's name and proposes the values it holds, as an
//!   ordinary [`Changeset`]: previewed, applied and undone like any other edit.
//! - [`renames`] proposes moving each file to the name [`Template::render`] gives it, as a
//!   [`Renames`]: its own preview and apply step, kept apart from tag edits, so a library
//!   is never retagged and moved in one go (retag, rescan, then move).

mod sanitize;
mod template;

use std::fmt;
use std::path::{Path, PathBuf};

pub use sanitize::NameRules;
pub use template::{ReadError, RenderError, Template, TemplateError};

use crate::changeset::{Changeset, Renames, Source};
use crate::field::Field;
use crate::store::FileTags;
use crate::tags::{InvalidValue, TagEdits};
use template::Slot;

/// Why a file's name gave no proposals.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FromNameError {
    /// The name doesn't fit the template.
    Read(ReadError),
    /// A value read doesn't suit its field, such as a track number that isn't a number.
    Invalid(InvalidValue),
}

impl fmt::Display for FromNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(e) => e.fmt(f),
            Self::Invalid(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FromNameError {}

/// Propose, for each file, the tag values its name holds under `template`.
///
/// Values are validated and normalised as any edit is (`06` becomes `6`). A file whose
/// name doesn't fit, or holds a value its field can't take, gets no proposals and is
/// listed with the reason instead. `%year%` isn't proposed when the file's date already
/// falls in that year, so a full date isn't cut back to its year.
///
/// # Errors
/// [`TemplateError::Adjacent`] if the template can't be read from names.
pub fn tags_from_names<'a>(
    template: &Template,
    files: impl IntoIterator<Item = (&'a Path, &'a FileTags)>,
    source: Source,
) -> Result<(Changeset, Vec<(PathBuf, FromNameError)>), TemplateError> {
    template.check_readable()?;
    let mut changes = Changeset::new();
    let mut failures = Vec::new();
    for (path, current) in files {
        match proposals(template, path, current) {
            Ok(edits) => {
                for (key, values) in edits {
                    changes.set(path, key, values, source);
                }
            }
            Err(error) => failures.push((path.to_owned(), error)),
        }
    }
    Ok((changes, failures))
}

/// Propose moving each file to the path `template` gives it: from `root` if the template
/// has folders, otherwise within the file's own folder. The extension is kept. A file the
/// template can't name (a placeholder with no value) is listed with the reason instead.
///
/// Preview the result with [`Renames::preview`]: it checks every move against the disk,
/// orders them, and adds the sidecars and folder files that go along.
pub fn renames<'a>(
    template: &Template,
    root: &Path,
    files: impl IntoIterator<Item = (&'a Path, &'a FileTags)>,
    rules: NameRules,
    source: Source,
) -> (Renames, Vec<(PathBuf, RenderError)>) {
    let mut renames = Renames::new(root);
    let mut failures = Vec::new();
    for (path, tags) in files {
        match template.render(tags, path.extension(), rules) {
            Ok(name) => {
                let base = if template.has_folders() {
                    root
                } else {
                    path.parent().unwrap_or(root)
                };
                renames.propose(path, base.join(name), source);
            }
            Err(error) => failures.push((path.to_owned(), error)),
        }
    }
    (renames, failures)
}

fn proposals(
    template: &Template,
    path: &Path,
    current: &FileTags,
) -> Result<Vec<(crate::TagKey, Vec<String>)>, FromNameError> {
    let mut edits = TagEdits::new();
    for (slot, value) in template.read_slots(path).map_err(FromNameError::Read)? {
        if slot == Slot::Year {
            let same_year = current
                .tags
                .date(Field::Date)
                .is_some_and(|d| d.get_year().to_string() == value);
            if same_year {
                continue;
            }
        }
        edits.insert_key(slot.key(), vec![value]);
    }
    let edits = edits.validated().map_err(FromNameError::Invalid)?;
    Ok(edits
        .iter()
        .map(|(field, values)| (field.into(), values.to_vec()))
        .chain(
            edits
                .custom()
                .map(|(key, values)| (key.clone().into(), values.to_vec())),
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{AudioFormat, Container};
    use crate::tags::TagSet;

    fn tags(date: Option<&str>) -> FileTags {
        let mut tags = TagSet::new();
        if let Some(date) = date {
            tags.set(Field::Date, [date]);
        }
        FileTags {
            format: AudioFormat::Flac,
            containers: vec![Container::VorbisComments],
            source: Some(Container::VorbisComments),
            tags,
            unmapped: Vec::new(),
            pictures: Vec::new(),
            partial: false,
        }
    }

    #[test]
    fn proposes_validated_values_and_lists_failures() {
        let template: Template = "%track% - %title% (%year%) %catalog code%".parse().unwrap();
        let full_date = tags(Some("1999-03-04"));
        let none = tags(None);
        let files = [
            (Path::new("/m/06 - Song (1999) ABC-1.flac"), &full_date),
            (Path::new("/m/07 - Other (2001) ABC-2.flac"), &none),
            (Path::new("/m/xx - Bad (2001) ABC-3.flac"), &none),
            (Path::new("/m/no match.flac"), &none),
        ];
        let (changes, failures) = tags_from_names(&template, files, Source::Manual).unwrap();

        let first = changes
            .edits(Path::new("/m/06 - Song (1999) ABC-1.flac"))
            .unwrap();
        assert_eq!(first.get(Field::Track), Some(&["6".to_owned()][..]));
        assert_eq!(
            first.get(Field::Date),
            None,
            "same year: the full date stays"
        );
        let custom: Vec<_> = first.custom().collect();
        assert_eq!(custom[0].0.as_str(), "catalog code");
        assert_eq!(custom[0].1, ["ABC-1"]);

        let second = changes
            .edits(Path::new("/m/07 - Other (2001) ABC-2.flac"))
            .unwrap();
        assert_eq!(second.get(Field::Date), Some(&["2001".to_owned()][..]));

        assert_eq!(failures.len(), 2);
        assert!(matches!(failures[0].1, FromNameError::Invalid(_)));
        assert_eq!(failures[1].1, FromNameError::Read(ReadError::NoMatch));
    }

    #[test]
    fn side_by_side_placeholders_are_refused() {
        let template: Template = "%track%%title%".parse().unwrap();
        let files: [(&Path, &FileTags); 0] = [];
        assert!(tags_from_names(&template, files, Source::Manual).is_err());
    }
}
