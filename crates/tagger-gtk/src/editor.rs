//! The tag editor: one entry per field, showing the selected files' values.
//!
//! As in the original Tagger, a field whose value differs across the selection shows
//! `<keep>`; typing a value sets it on every selected file, and clearing it removes the
//! field. Edits only build the pending changeset. Nothing is written until Save, which
//! opens the review.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use tagger_core::changeset::Source;
use tagger_core::library::Track;
use tagger_core::{Field, TagKey};

use crate::app::App;

/// Shown where the selected files hold different values.
pub(crate) const KEEP: &str = "<keep>";

/// Values of a multi-valued field are shown joined by this, as Picard shows them.
const JOIN: &str = "; ";

/// The original Tagger's fields, in its order, with its labels.
const MAIN: &[(Field, &str)] = &[
    (Field::Title, "Title"),
    (Field::Artist, "Artist"),
    (Field::Album, "Album"),
    (Field::Date, "Year / Date"),
    (Field::Track, "Track"),
    (Field::TrackTotal, "Track Total"),
    (Field::AlbumArtist, "Album Artist"),
    (Field::Genre, "Genre"),
    (Field::Comment, "Comment"),
    (Field::Bpm, "BPM"),
    (Field::Composer, "Composer"),
    (Field::Subtitle, "Subtitle (Description)"),
    (Field::Disc, "Disc"),
    (Field::DiscTotal, "Disc Total"),
    (Field::RecordLabel, "Publisher (Label)"),
    (Field::ReleaseDate, "Publishing Date"),
];

/// Fields left out of the editor: lyrics are multi-line, and get their own dialog later.
const HIDDEN: &[Field] = &[Field::Lyrics];

/// One editable value.
#[derive(Debug)]
struct Entry {
    key: TagKey,
    multi: bool,
    row: adw::EntryRow,
}

/// The editor pane.
#[derive(Debug)]
pub(crate) struct Editor {
    page: adw::PreferencesPage,
    summary: adw::PreferencesGroup,
    cover: adw::ActionRow,
    format: adw::ActionRow,
    entries: Vec<Entry>,
    custom_group: adw::PreferencesGroup,
    custom: RefCell<Vec<Entry>>,
    /// Set while the editor fills its entries, so that doesn't count as an edit.
    filling: Cell<bool>,
}

fn entry_row(title: &str) -> adw::EntryRow {
    adw::EntryRow::builder()
        .title(title)
        .use_markup(false)
        .build()
}

impl Editor {
    pub(crate) fn new() -> Self {
        let page = adw::PreferencesPage::builder().width_request(380).build();

        let summary = adw::PreferencesGroup::builder()
            .title("No Selection")
            .build();
        let format = adw::ActionRow::builder()
            .title("Format")
            .use_markup(false)
            .build();
        let cover = adw::ActionRow::builder()
            .title("Front Cover")
            .use_markup(false)
            .build();
        summary.add(&format);
        summary.add(&cover);
        page.add(&summary);

        let mut entries = Vec::new();
        let main = adw::PreferencesGroup::builder().title("Tags").build();
        for &(field, label) in MAIN {
            let row = entry_row(label);
            main.add(&row);
            entries.push(Entry {
                key: field.into(),
                multi: field.is_multi_valued(),
                row,
            });
        }
        page.add(&main);

        let more = adw::PreferencesGroup::builder()
            .title("More Fields")
            .description("Every other field TaggerTuned knows, by its Picard name.")
            .build();
        let expander = adw::ExpanderRow::builder()
            .title("All Fields")
            .use_markup(false)
            .build();
        for &field in Field::ALL {
            if HIDDEN.contains(&field) || MAIN.iter().any(|&(f, _)| f == field) {
                continue;
            }
            let row = entry_row(field.name());
            expander.add_row(&row);
            entries.push(Entry {
                key: field.into(),
                multi: field.is_multi_valued(),
                row,
            });
        }
        more.add(&expander);
        page.add(&more);

        let custom_group = adw::PreferencesGroup::builder()
            .title("Custom Tags")
            .description("Tags outside the standard fields, as the files name them.")
            .build();
        page.add(&custom_group);

        page.set_sensitive(false);
        Self {
            page,
            summary,
            cover,
            format,
            entries,
            custom_group,
            custom: RefCell::new(Vec::new()),
            filling: Cell::new(false),
        }
    }

    pub(crate) fn widget(&self) -> &adw::PreferencesPage {
        &self.page
    }

    /// Hook the standard entries up to the pending changeset.
    pub(crate) fn connect(&self, app: &Rc<App>) {
        for entry in &self.entries {
            watch(app, entry);
        }
    }

    /// Show the selected files' values.
    pub(crate) fn show(&self, app: &Rc<App>) {
        self.filling.set(true);
        let paths = app.selected_paths();
        let library = app.library.borrow();
        let tracks: Vec<&Track> = library
            .as_ref()
            .map(|l| paths.iter().filter_map(|p| l.track(p)).collect())
            .unwrap_or_default();
        let pending = pending_values(app, &paths);

        self.page.set_sensitive(!tracks.is_empty());
        self.summary.set_title(&match tracks.len() {
            0 => "No Selection".to_owned(),
            1 => tracks[0]
                .path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            n => format!("{n} Files Selected"),
        });
        self.summary.set_description(match tracks.len() {
            1 => tracks[0].path.parent().and_then(Path::to_str),
            _ => None,
        });
        self.format.set_subtitle(&format_summary(&tracks));
        self.cover.set_subtitle(&cover_summary(&tracks));

        for entry in &self.entries {
            entry.row.set_text(&shown(&tracks, &pending, &entry.key));
        }

        // Custom tags: one entry for each key any selected file has.
        let mut custom = self.custom.borrow_mut();
        for entry in custom.drain(..) {
            self.custom_group.remove(&entry.row);
        }
        let keys: BTreeSet<_> = tracks
            .iter()
            .flat_map(|t| t.tags.custom().into_keys())
            .collect();
        for key in keys {
            let row = entry_row(key.as_str());
            let entry = Entry {
                key: key.into(),
                multi: true,
                row,
            };
            entry.row.set_text(&shown(&tracks, &pending, &entry.key));
            self.custom_group.add(&entry.row);
            custom.push(entry);
        }
        self.custom_group.set_visible(!custom.is_empty());
        drop(custom);
        drop(library);
        // Custom rows are new widgets each time, so they're hooked up here.
        for entry in self.custom.borrow().iter() {
            watch(app, entry);
        }
        self.filling.set(false);
    }
}

/// Turn edits of `entry` into pending changes for the selected files.
fn watch(app: &Rc<App>, entry: &Entry) {
    let weak = Rc::downgrade(app);
    let key = entry.key.clone();
    let multi = entry.multi;
    entry.row.connect_changed(move |row| {
        let Some(app) = weak.upgrade() else { return };
        if app.editor.filling.get() {
            return;
        }
        edit(&app, &key, multi, &row.text());
    });
}

/// Record `text` as the new value of `key` for every selected file.
fn edit(app: &App, key: &TagKey, multi: bool, text: &str) {
    let values = (text != KEEP).then(|| parse(text, multi));
    let paths = app.selected_paths();
    {
        let library = app.library.borrow();
        let Some(library) = library.as_ref() else {
            return;
        };
        let mut pending = app.pending.borrow_mut();
        for path in &paths {
            let Some(track) = library.track(path) else {
                continue;
            };
            match &values {
                Some(values) if track.tags.values(key) != *values => {
                    pending.set(path, key.clone(), values.clone(), Source::Manual);
                }
                _ => {
                    pending.discard(path, key.clone());
                }
            }
        }
    }
    app.pending_changed(&paths);
}

/// An entry's text as values: split at `;` for multi-valued fields, none when empty.
fn parse(text: &str, multi: bool) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() {
        Vec::new()
    } else if multi {
        text.split(';')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![text.to_owned()]
    }
}

/// The pending values of the selected files, by file and key.
fn pending_values(app: &App, paths: &[PathBuf]) -> HashMap<PathBuf, HashMap<TagKey, Vec<String>>> {
    let pending = app.pending.borrow();
    let mut values: HashMap<PathBuf, HashMap<TagKey, Vec<String>>> = HashMap::new();
    if pending.is_empty() {
        return values;
    }
    let wanted: BTreeSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    for (path, changes) in pending.iter() {
        if wanted.contains(path) {
            values.insert(
                path.to_owned(),
                changes
                    .map(|(key, change)| (key.clone(), change.values.clone()))
                    .collect(),
            );
        }
    }
    values
}

/// What the entry for `key` shows: the common value, or [`KEEP`] if they differ.
fn shown(
    tracks: &[&Track],
    pending: &HashMap<PathBuf, HashMap<TagKey, Vec<String>>>,
    key: &TagKey,
) -> String {
    let value = |track: &Track| {
        pending
            .get(&track.path)
            .and_then(|changes| changes.get(key).cloned())
            .unwrap_or_else(|| track.tags.values(key))
    };
    let Some((first, rest)) = tracks.split_first() else {
        return String::new();
    };
    let first = value(first);
    if rest.iter().all(|t| value(t) == first) {
        first.join(JOIN)
    } else {
        KEEP.to_owned()
    }
}

fn format_summary(tracks: &[&Track]) -> String {
    let formats: BTreeSet<String> = tracks
        .iter()
        .map(|t| {
            let source = t
                .tags
                .source
                .as_ref()
                .map_or_else(|| "no tags".to_owned(), |c| format!("{c:?}"));
            format!("{:?} ({source})", t.tags.format)
        })
        .collect();
    formats.into_iter().collect::<Vec<_>>().join(", ")
}

fn cover_summary(tracks: &[&Track]) -> String {
    let covers: BTreeSet<String> = tracks
        .iter()
        .map(|t| match t.tags.cover() {
            None => "None".to_owned(),
            Some(cover) => match cover.dimensions {
                Some((w, h)) => format!("{} {w}×{h}", cover.mime),
                None => cover.mime.clone(),
            },
        })
        .collect();
    match covers.len() {
        0 => String::new(),
        1 => covers.into_iter().next().unwrap_or_default(),
        _ => "Differs".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parse_splits_only_multi_valued_fields() {
        assert_eq!(parse("  ", true), Vec::<String>::new());
        assert_eq!(parse("A; B;; C ", true), ["A", "B", "C"]);
        assert_eq!(parse("Rock; Roll", false), ["Rock; Roll"]);
    }
}
