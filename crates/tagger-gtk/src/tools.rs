//! The tools that propose changes on their own: file names ↔ tags by template, undo from
//! history, and MusicBrainz matching. Each ends in the review.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use adw::prelude::*;
use gtk::glib;
use tagger_core::Mbid;
use tagger_core::changeset::{BatchId, BatchSummary, Journal, Source};
use tagger_core::library::Track;
use tagger_core::naming::{self, NameRules, Template};
use tagger_core::store::{FileTags, LoftyStore};
use tagger_mb::matching::{match_release, query_for};
use tagger_mb::musicbrainz::{Release, ReleaseQuery};

use crate::app::{After, App, journal_dir};
use crate::{review, runtime};

/// The original Tagger's file name presets, plus a numbered one.
const NAME_PRESETS: &[&str] = &[
    "%track% %title%",
    "%artist%- %title%",
    "%title%- %artist%",
    "%track%- %title%",
    "%title%",
];

/// Presets for renaming, including folder layouts (paths from the library root).
const RENAME_PRESETS: &[&str] = &[
    "%track% %title%",
    "%artist%- %title%",
    "%track%- %title%",
    "%albumartist%/%album%/%track% %title%",
    "%albumartist%/%album% (%year%)/%disc%-%track% %title%",
];

/// How many releases a search lists.
const SEARCH_LIMIT: u8 = 15;

/// Ask for a template, offering presets. `None` if cancelled.
async fn ask_template(app: &App, heading: &str, body: &str, presets: &[&str]) -> Option<String> {
    let entry = gtk::Entry::builder()
        .text(presets[0])
        .activates_default(true)
        .hexpand(true)
        .build();
    let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
    list.append(&entry);
    let flow = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(2)
        .column_spacing(6)
        .row_spacing(6)
        .build();
    for preset in presets {
        let button = gtk::Button::builder()
            .label(*preset)
            .css_classes(["flat"])
            .build();
        let entry = entry.clone();
        let preset = (*preset).to_owned();
        button.connect_clicked(move |_| entry.set_text(&preset));
        flow.insert(&button, -1);
    }
    list.append(&flow);

    let dialog = adw::AlertDialog::new(Some(heading), Some(body));
    dialog.add_responses(&[("cancel", "Cancel"), ("preview", "Preview")]);
    dialog.set_response_appearance("preview", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("preview"));
    dialog.set_close_response("cancel");
    dialog.set_extra_child(Some(&list));
    let response = dialog.choose_future(Some(&app.window)).await;
    (response == "preview").then(|| entry.text().trim().to_owned())
}

/// The selected tracks' paths and tags, for the naming functions.
fn selected_files(app: &App) -> Vec<(PathBuf, FileTags)> {
    let library = app.library.borrow();
    let Some(library) = library.as_ref() else {
        return Vec::new();
    };
    app.selected_paths()
        .into_iter()
        .filter_map(|path| library.track(&path).map(|t| (path, t.tags.clone())))
        .collect()
}

fn relative(root: Option<&Path>, path: &Path) -> String {
    root.and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Fill tags from the selected files' names.
pub(crate) fn tags_from_names(app: &Rc<App>) {
    if !app.ready_for_tool(true) {
        return;
    }
    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        let Some(text) = ask_template(
            &app,
            "Tags from File Names",
            "Read tag values out of the selected files' names. %field% marks a value, \
             e.g. %track%, %title%, %artist% or %year%. Only the name is read, without \
             its extension.",
            NAME_PRESETS,
        )
        .await
        else {
            return;
        };
        let template: Template = match text.parse() {
            Ok(template) => template,
            Err(error) => return app.toast(&format!("That template doesn't work: {error}")),
        };
        let files = selected_files(&app);
        let root = app.root();
        let result = naming::tags_from_names(
            &template,
            files.iter().map(|(path, tags)| (path.as_path(), tags)),
            Source::Manual,
        );
        let (changes, failures) = match result {
            Ok(result) => result,
            Err(error) => {
                return app.toast(&format!("That template can't be read from names: {error}"));
            }
        };
        let notes: Vec<String> = failures
            .iter()
            .map(|(path, error)| format!("{}: {error}", relative(root.as_deref(), path)))
            .collect();
        let preview = runtime::blocking(move || changes.preview(&LoftyStore::new())).await;
        review::changes(
            &app,
            "Tags from File Names",
            &notes,
            preview,
            Some(format!("Tags from file names: {text}")),
            None,
            After::Refresh,
        );
    });
}

/// Rename (or move) the selected files from their tags.
pub(crate) fn rename_from_tags(app: &Rc<App>) {
    if !app.ready_for_tool(true) {
        return;
    }
    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        let Some(text) = ask_template(
            &app,
            "Rename Files from Tags",
            "Name the selected files from their tags. Use / for folders, counted from the \
             open folder; without /, files are renamed where they are. Extensions are kept.",
            RENAME_PRESETS,
        )
        .await
        else {
            return;
        };
        let template: Template = match text.parse() {
            Ok(template) => template,
            Err(error) => return app.toast(&format!("That template doesn't work: {error}")),
        };
        let Some(root) = app.root() else { return };
        let files = selected_files(&app);
        let (renames, failures) = naming::renames(
            &template,
            &root,
            files.iter().map(|(path, tags)| (path.as_path(), tags)),
            NameRules::default(),
            Source::Manual,
        );
        let notes: Vec<String> = failures
            .iter()
            .map(|(path, error)| format!("{}: {error}", relative(Some(&root), path)))
            .collect();
        let preview = runtime::blocking(move || renames.preview()).await;
        review::renames(
            &app,
            "Rename Files",
            &notes,
            preview,
            Some(format!("Rename from tags: {text}")),
            None,
        );
    });
}

fn describe(batch: &BatchSummary) -> (String, String) {
    let when = batch
        .created
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .and_then(|secs| glib::DateTime::from_unix_local(secs).ok())
        .and_then(|time| time.format("%Y-%m-%d %H:%M").ok())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let title = batch
        .label
        .clone()
        .unwrap_or_else(|| format!("Batch {}", batch.id.as_str()));
    let mut subtitle = format!(
        "{when} · {} file{}",
        batch.files,
        if batch.files == 1 { "" } else { "s" }
    );
    if batch.interrupted > 0 {
        let _ = write!(subtitle, " · {} interrupted", batch.interrupted);
    }
    if batch.undoes.is_some() {
        subtitle.push_str(" · an undo");
    }
    if batch.undone_by.is_some() {
        subtitle.push_str(" · undone");
    }
    (title, subtitle)
}

/// List past writes, newest first, each with an Undo button.
pub(crate) fn history(app: &Rc<App>) {
    let batches = match Journal::open(journal_dir()).and_then(|j| j.batches()) {
        Ok(mut batches) => {
            batches.sort_by_key(|b| std::cmp::Reverse(b.created));
            batches
        }
        Err(error) => return app.toast(&format!("Couldn't read the history: {error}")),
    };
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::builder()
        .title("Recent Changes")
        .description("Undo puts back what each batch replaced, after a review. Batches are kept for 90 days.")
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title("History")
        .content_width(720)
        .content_height(560)
        .child(&view)
        .build();
    if batches.is_empty() {
        group.add(
            &adw::ActionRow::builder()
                .title("Nothing written yet")
                .build(),
        );
    }
    for batch in batches {
        let (title, subtitle) = describe(&batch);
        let row = adw::ActionRow::builder()
            .title(&title)
            .subtitle(&subtitle)
            .use_markup(false)
            .build();
        if batch.undone_by.is_none() {
            let button = gtk::Button::builder()
                .label("Undo")
                .valign(gtk::Align::Center)
                .build();
            let weak = Rc::downgrade(app);
            let dialog = dialog.downgrade();
            let id = batch.id.clone();
            button.connect_clicked(move |_| {
                let Some(app) = weak.upgrade() else { return };
                if !app.ready_for_tool(false) {
                    return;
                }
                if let Some(dialog) = dialog.upgrade() {
                    dialog.close();
                }
                let (id, title) = (id.clone(), title.clone());
                glib::spawn_future_local(async move { undo(&app, id, &title).await });
            });
            row.add_suffix(&button);
        }
        group.add(&row);
    }
    page.add(&group);
    dialog.present(Some(&app.window));
}

async fn undo(app: &Rc<App>, id: BatchId, title: &str) {
    let batch = id.clone();
    let plan = runtime::blocking(move || {
        Journal::open(journal_dir())
            .and_then(|journal| journal.undo_plan(&batch, &LoftyStore::new()))
            .map_err(|e| e.to_string())
    })
    .await;
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) => return app.toast(&format!("Can't undo that: {error}")),
    };
    let root = app.root();
    let rel = |p: &Path| relative(root.as_deref(), p);
    let mut notes = Vec::new();
    for (path, keys) in &plan.conflicts {
        let keys: Vec<String> = keys.iter().map(ToString::to_string).collect();
        notes.push(format!(
            "{}: changed again since, left as is: {}",
            rel(path),
            keys.join(", ")
        ));
    }
    for (path, kinds) in &plan.picture_conflicts {
        notes.push(format!(
            "{}: {} picture(s) changed again since, left as is",
            rel(path),
            kinds.len()
        ));
    }
    for (path, kind) in &plan.lost_pictures {
        notes.push(format!(
            "{}: the old {kind} picture wasn't kept and can't be restored",
            rel(path)
        ));
    }
    for (from, to) in plan.move_conflicts.iter().chain(&plan.interrupted_moves) {
        notes.push(format!(
            "{} → {}: moved again or interrupted; check by hand",
            rel(from),
            rel(to)
        ));
    }
    for (path, error) in &plan.unreadable {
        notes.push(format!("{}: {error}", rel(path)));
    }
    let label = Some(format!("Undo: {title}"));
    if plan.renames.is_empty() {
        let changes = plan.changes;
        let preview = runtime::blocking(move || changes.preview(&LoftyStore::new())).await;
        review::changes(
            app,
            "Undo",
            &notes,
            preview,
            label,
            Some(id),
            After::Refresh,
        );
    } else {
        let renames = plan.renames;
        let preview = runtime::blocking(move || renames.preview()).await;
        review::renames(app, "Undo Renames", &notes, preview, label, Some(id));
    }
}

/// A release MBID from a pasted ID or musicbrainz.org link.
fn release_id(text: &str) -> Option<Mbid> {
    text.trim()
        .split(['/', '?', '#'])
        .find_map(|part| part.parse::<Mbid>().ok())
}

fn release_summary(release: &Release) -> String {
    let formats: Vec<String> = release
        .media
        .iter()
        .filter_map(|m| m.format.clone())
        .collect();
    let mut parts = vec![release.artist_credit.display()];
    parts.extend(release.date.clone());
    parts.extend(release.country.clone());
    if let Some(count) = release.track_count {
        parts.push(format!("{count} tracks"));
    }
    if !formats.is_empty() {
        parts.push(formats.join(" + "));
    }
    parts.extend(
        release
            .label_info
            .iter()
            .find_map(|l| l.catalog_number.clone()),
    );
    parts.extend(release.barcode.clone());
    if let Some(score) = release.score {
        parts.push(format!("{score}% match"));
    }
    parts.join(" · ")
}

/// Find the selected album on MusicBrainz, pick a release, and review the tags it gives.
pub(crate) fn match_album(app: &Rc<App>) {
    if !app.ready_for_tool(true) {
        return;
    }
    let client = match app.musicbrainz() {
        Ok(client) => client,
        Err(error) => return app.toast(&format!("Can't reach MusicBrainz: {error}")),
    };
    let query = {
        let library = app.library.borrow();
        let Some(library) = library.as_ref() else {
            return;
        };
        let paths = app.selected_paths();
        let tracks: Vec<&Track> = paths.iter().filter_map(|p| library.track(p)).collect();
        query_for(&tracks)
    };

    let album = adw::EntryRow::builder()
        .title("Album")
        .text(query.title.clone().unwrap_or_default())
        .build();
    let artist = adw::EntryRow::builder()
        .title("Artist")
        .text(query.artist.clone().unwrap_or_default())
        .build();
    let id_row = adw::EntryRow::builder()
        .title("Or paste a release ID or musicbrainz.org link")
        .show_apply_button(true)
        .build();
    let search = gtk::Button::builder()
        .label("Search")
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .css_classes(["suggested-action"])
        .build();
    let form = adw::PreferencesGroup::builder()
        .title("Find the Release")
        .description(
            "Pick the exact release (country, format, label), since track lists and dates \
             differ between them.",
        )
        .header_suffix(&search)
        .build();
    form.add(&album);
    form.add(&artist);
    form.add(&id_row);
    let results = adw::PreferencesGroup::builder().title("Releases").build();
    let page = adw::PreferencesPage::new();
    page.add(&form);
    page.add(&results);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title("Match on MusicBrainz")
        .content_width(760)
        .content_height(640)
        .child(&view)
        .build();

    let shown_rows: Rc<RefCell<Vec<adw::ActionRow>>> = Rc::default();
    let set_status = {
        let (results, shown_rows) = (results.clone(), Rc::clone(&shown_rows));
        move |text: &str| {
            for row in shown_rows.borrow_mut().drain(..) {
                results.remove(&row);
            }
            let row = adw::ActionRow::builder()
                .title(text)
                .use_markup(false)
                .build();
            results.add(&row);
            shown_rows.borrow_mut().push(row);
        }
    };

    // Picking a release closes the dialog and opens the review.
    let choose = {
        let (app, dialog, client) = (Rc::clone(app), dialog.downgrade(), client.clone());
        Rc::new(move |id: Mbid| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            let (app, client) = (Rc::clone(&app), client.clone());
            glib::spawn_future_local(async move { review_release(&app, client, id).await });
        })
    };

    let run_search = {
        let (album, artist, results, shown_rows) = (
            album.clone(),
            artist.clone(),
            results.clone(),
            Rc::clone(&shown_rows),
        );
        let (client, choose, set_status) = (client.clone(), Rc::clone(&choose), set_status.clone());
        let tracks = query.tracks;
        Rc::new(move || {
            let query = ReleaseQuery {
                title: Some(album.text().trim().to_owned()).filter(|s| !s.is_empty()),
                artist: Some(artist.text().trim().to_owned()).filter(|s| !s.is_empty()),
                tracks,
                ..ReleaseQuery::default()
            };
            set_status("Searching…");
            let (client, choose, set_status) =
                (client.clone(), Rc::clone(&choose), set_status.clone());
            let (results, shown_rows) = (results.clone(), Rc::clone(&shown_rows));
            glib::spawn_future_local(async move {
                let found =
                    runtime::spawn(
                        async move { client.search_releases(&query, SEARCH_LIMIT, 0).await },
                    )
                    .await;
                match found {
                    Ok(found) if found.releases.is_empty() => set_status("No releases found"),
                    Ok(found) => {
                        set_status("");
                        for row in shown_rows.borrow_mut().drain(..) {
                            results.remove(&row);
                        }
                        for release in found.releases {
                            let mut title = release.title.clone();
                            if let Some(note) = &release.disambiguation {
                                let _ = write!(title, " ({note})");
                            }
                            let row = adw::ActionRow::builder()
                                .title(&title)
                                .subtitle(release_summary(&release))
                                .use_markup(false)
                                .activatable(true)
                                .build();
                            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
                            let (choose, id) = (Rc::clone(&choose), release.id.clone());
                            row.connect_activated(move |_| choose(id.clone()));
                            results.add(&row);
                            shown_rows.borrow_mut().push(row);
                        }
                    }
                    Err(error) => set_status(&format!("Search failed: {error}")),
                }
            });
        })
    };
    {
        let run_search = Rc::clone(&run_search);
        search.connect_clicked(move |_| run_search());
    }
    for entry in [&album, &artist] {
        let run_search = Rc::clone(&run_search);
        entry.connect_entry_activated(move |_| run_search());
    }
    {
        let app = Rc::clone(app);
        id_row.connect_apply(move |row| match release_id(&row.text()) {
            Some(id) => choose(id),
            None => app.toast("That isn't a MusicBrainz release ID or link"),
        });
    }
    dialog.present(Some(&app.window));
    run_search();
}

async fn review_release(app: &Rc<App>, client: tagger_mb::musicbrainz::MusicBrainz, id: Mbid) {
    app.toast("Fetching the release from MusicBrainz…");
    app.set_busy(true);
    let release = runtime::spawn(async move { client.release(&id).await }).await;
    app.set_busy(false);
    let release = match release {
        Ok(release) => release,
        Err(error) => return app.toast(&format!("Couldn't fetch the release: {error}")),
    };
    let matched = {
        let library = app.library.borrow();
        let Some(library) = library.as_ref() else {
            return;
        };
        let paths = app.selected_paths();
        let tracks: Vec<&Track> = paths.iter().filter_map(|p| library.track(p)).collect();
        match_release(&release, &tracks)
    };
    let root = app.root();
    let total: usize = release.media.iter().map(|m| m.tracks.len()).sum();
    let mut notes = vec![format!(
        "Paired {} of the {} selected files with the release's {total} tracks, by disc and track number.",
        matched.pairs.len(),
        matched.pairs.len() + matched.unmatched_files.len(),
    )];
    for path in &matched.unmatched_files {
        notes.push(format!(
            "No release track for {}",
            relative(root.as_deref(), path)
        ));
    }
    for track in &matched.unmatched_tracks {
        notes.push(format!("No file for track {track}"));
    }
    let heading = format!("MusicBrainz: {}", release.title);
    let label = Some(format!(
        "MusicBrainz: {} – {}",
        release.artist_credit.display(),
        release.title
    ));
    let changes = matched.changeset;
    let preview = runtime::blocking(move || changes.preview(&LoftyStore::new())).await;
    review::changes(app, &heading, &notes, preview, label, None, After::Refresh);
}

#[cfg(test)]
mod tests {
    use super::release_id;

    #[test]
    fn release_ids_come_from_links_or_bare_ids() {
        let id = "b84ee12a-09ef-421b-82de-0441a926375b";
        assert_eq!(release_id(id).unwrap().to_string(), id);
        let link = format!("https://musicbrainz.org/release/{id}?tab=tracks");
        assert_eq!(release_id(&link).unwrap().to_string(), id);
        assert!(release_id("not an id").is_none());
    }
}
