//! The review: every write is shown here, file by file and field by field, before it
//! happens. Changes can be unticked one at a time or a whole file at once.

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use tagger_core::changeset::{
    ApplyOptions, BatchId, FilePreview, Journal, MoveKind, Preview, RenamePreview, Source, apply,
    apply_renames,
};
use tagger_core::store::LoftyStore;
use tagger_core::{PictureKind, TagKey};

use crate::app::{After, App, journal_dir};
use crate::runtime;

/// Longest value shown in full; longer ones (lyrics, long comments) are cut short.
const SHOWN_CHARS: usize = 160;

/// One change the user can untick.
#[derive(Debug)]
enum Check {
    Field(PathBuf, TagKey, gtk::CheckButton),
    Pictures(PathBuf, PictureKind, gtk::CheckButton),
    Folder(PathBuf, gtk::CheckButton),
}

impl Check {
    fn ticked(&self) -> bool {
        match self {
            Self::Field(.., check) | Self::Pictures(.., check) | Self::Folder(_, check) => {
                check.is_active()
            }
        }
    }
}

fn shown(values: &[String]) -> String {
    if values.is_empty() {
        return "(none)".to_owned();
    }
    let text = values.join("; ").replace('\n', " ⏎ ");
    if text.chars().count() > SHOWN_CHARS {
        let cut: String = text.chars().take(SHOWN_CHARS).collect();
        format!("{cut}…")
    } else {
        text
    }
}

fn source_label(source: Source) -> &'static str {
    match source {
        Source::Manual => "You",
        Source::MusicBrainz => "MusicBrainz",
        Source::Assistant => "Assistant",
        Source::Undo => "Undo",
        _ => "",
    }
}

fn relative(root: Option<&Path>, path: &Path) -> String {
    root.and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .display()
        .to_string()
}

fn text_row(title: &str, subtitle: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .use_markup(false)
        .subtitle_selectable(true)
        .build()
}

fn check_button() -> gtk::CheckButton {
    gtk::CheckButton::builder()
        .active(true)
        .valign(gtk::Align::Center)
        .build()
}

/// A dialog with a scrolling page, Cancel and an Apply button.
fn dialog(heading: &str, apply_label: &str) -> (adw::Dialog, adw::PreferencesPage, gtk::Button) {
    let page = adw::PreferencesPage::new();
    let cancel = gtk::Button::with_label("Cancel");
    let apply = gtk::Button::builder()
        .label(apply_label)
        .css_classes(["suggested-action"])
        .build();
    let buttons = gtk::Box::builder()
        .spacing(12)
        .halign(gtk::Align::End)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    buttons.append(&cancel);
    buttons.append(&apply);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&page));
    view.add_bottom_bar(&buttons);
    let dialog = adw::Dialog::builder()
        .title(heading)
        .content_width(900)
        .content_height(680)
        .child(&view)
        .build();
    let weak = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.close();
        }
    });
    (dialog, page, apply)
}

fn notes_group(page: &adw::PreferencesPage, notes: &[String]) {
    if notes.is_empty() {
        return;
    }
    let group = adw::PreferencesGroup::builder().title("Notes").build();
    for note in notes {
        group.add(
            &adw::ActionRow::builder()
                .title(note)
                .use_markup(false)
                .title_selectable(true)
                .build(),
        );
    }
    page.add(&group);
}

/// Review a tag preview, then apply what's left ticked.
pub(crate) fn changes(
    app: &Rc<App>,
    heading: &str,
    notes: &[String],
    preview: Preview,
    label: Option<String>,
    undoes: Option<BatchId>,
    after: After,
) {
    let unchanged: Vec<PathBuf> = preview
        .files()
        .iter()
        .filter_map(|f| match f {
            FilePreview::Unchanged(path) => Some(path.clone()),
            _ => None,
        })
        .collect();
    let failures = preview.failures().count();
    if preview.is_empty() && failures == 0 && notes.is_empty() {
        app.toast("Nothing to change: the files already hold these values");
        if after == After::Save {
            let mut pending = app.pending.borrow_mut();
            for path in &unchanged {
                pending.discard_file(path);
            }
            drop(pending);
            app.reload_rows();
        }
        return;
    }

    let root = app.root();
    let (dialog, page, apply_button) = dialog(heading, "Apply");
    notes_group(&page, notes);

    let mut checks = Vec::new();
    let files = preview.diffs().count();
    let group = adw::PreferencesGroup::builder()
        .title(format!(
            "{} change{} to {files} file{}",
            preview.change_count(),
            if preview.change_count() == 1 { "" } else { "s" },
            if files == 1 { "" } else { "s" },
        ))
        .description("Untick anything you don't want written.")
        .build();
    for diff in preview.diffs() {
        let name = diff
            .path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let folder = diff
            .path
            .parent()
            .map(|p| relative(root.as_deref(), p))
            .unwrap_or_default();
        let expander = adw::ExpanderRow::builder()
            .title(&name)
            .subtitle(&folder)
            .use_markup(false)
            .expanded(files <= 3)
            .build();
        let file_check = check_button();
        expander.add_prefix(&file_check);
        let mut children = Vec::new();
        for field in &diff.fields {
            let row = text_row(
                &field.key.to_string(),
                &format!("{}  →  {}", shown(&field.before), shown(&field.after)),
            );
            let check = check_button();
            row.add_prefix(&check);
            row.add_suffix(
                &gtk::Label::builder()
                    .label(source_label(field.source))
                    .css_classes(["dim-label"])
                    .build(),
            );
            expander.add_row(&row);
            children.push(check.clone());
            checks.push(Check::Field(diff.path.clone(), field.key.clone(), check));
        }
        for pictures in &diff.pictures {
            let row = text_row(
                &format!("{} picture", pictures.kind),
                &format!("{} → {}", pictures.before.len(), pictures.after.len()),
            );
            let check = check_button();
            row.add_prefix(&check);
            expander.add_row(&row);
            children.push(check.clone());
            checks.push(Check::Pictures(diff.path.clone(), pictures.kind, check));
        }
        file_check.connect_toggled(move |file| {
            for child in &children {
                child.set_active(file.is_active());
            }
        });
        group.add(&expander);
    }
    if files > 0 {
        page.add(&group);
    }

    let folders: Vec<_> = preview.folder_diffs().collect();
    if !folders.is_empty() {
        let group = adw::PreferencesGroup::builder()
            .title("Folder Images")
            .build();
        for folder in folders {
            let row = text_row(
                &relative(root.as_deref(), folder.folder.as_path()),
                "New folder image",
            );
            let check = check_button();
            row.add_prefix(&check);
            group.add(&row);
            checks.push(Check::Folder(folder.folder.clone(), check));
        }
        page.add(&group);
    }

    if failures > 0 {
        let group = adw::PreferencesGroup::builder()
            .title("Can't Change")
            .description("These files will be left alone.")
            .build();
        for (path, error) in preview.failures() {
            group.add(&text_row(
                &relative(root.as_deref(), path),
                &error.to_string(),
            ));
        }
        page.add(&group);
    }
    apply_button.set_sensitive(files > 0 || preview.folder_diffs().next().is_some());

    let preview = RefCell::new(Some(preview));
    let weak_dialog = dialog.downgrade();
    let app_for_apply = Rc::clone(app);
    apply_button.connect_clicked(move |_| {
        let Some(mut preview) = preview.borrow_mut().take() else {
            return;
        };
        for check in checks.iter().filter(|c| !c.ticked()) {
            match check {
                Check::Field(path, key, _) => {
                    preview.reject(path, key.clone());
                }
                Check::Pictures(path, kind, _) => {
                    preview.reject_pictures(path, *kind);
                }
                Check::Folder(folder, _) => {
                    preview.reject_folder(folder);
                }
            }
        }
        if let Some(dialog) = weak_dialog.upgrade() {
            dialog.close();
        }
        let options = ApplyOptions {
            preserve_mtime: false,
            label: label.clone(),
            undoes: undoes.clone(),
        };
        let app = Rc::clone(&app_for_apply);
        let unchanged = unchanged.clone();
        glib::spawn_future_local(async move {
            app.set_busy(true);
            let result = runtime::blocking(move || {
                let journal = Journal::open(journal_dir()).map_err(|e| e.to_string())?;
                Ok::<_, String>(apply(&preview, &LoftyStore::new(), &journal, &options))
            })
            .await;
            app.set_busy(false);
            match result {
                Ok(report) => app.applied(&report, after, &unchanged),
                Err(error) => app.toast(&format!(
                    "Nothing written: the undo journal failed: {error}"
                )),
            }
        });
    });
    dialog.present(Some(&app.window));
}

/// Review a set of file moves, then make them.
pub(crate) fn renames(
    app: &Rc<App>,
    heading: &str,
    notes: &[String],
    preview: RenamePreview,
    label: Option<String>,
    undoes: Option<BatchId>,
) {
    if preview.moves.is_empty() && preview.refused.is_empty() && notes.is_empty() {
        app.toast("Nothing to rename: every file already has that name");
        return;
    }
    let root = app.root();
    let rel = |p: &Path| relative(root.as_deref(), p);
    let (dialog, page, apply_button) = dialog(heading, "Move Files");
    notes_group(&page, notes);

    if !preview.moves.is_empty() {
        let group = adw::PreferencesGroup::builder()
            .title(format!(
                "{} file{} will move",
                preview.moves.len(),
                if preview.moves.len() == 1 { "" } else { "s" }
            ))
            .description("Existing files are never overwritten. Folders left empty stay in place.")
            .build();
        for step in &preview.moves {
            let row = text_row(&rel(&step.to), &format!("from {}", rel(&step.from)));
            let kind = match step.kind {
                MoveKind::Sidecar => "follows its track",
                MoveKind::FolderFile => "folder file",
                _ => "",
            };
            row.add_suffix(
                &gtk::Label::builder()
                    .label(kind)
                    .css_classes(["dim-label"])
                    .build(),
            );
            group.add(&row);
        }
        page.add(&group);
    }
    if !preview.refused.is_empty() {
        let group = adw::PreferencesGroup::builder().title("Won't Move").build();
        for (from, to, why) in &preview.refused {
            group.add(&text_row(&rel(from), &format!("{why:?}: {}", rel(to))));
        }
        page.add(&group);
    }
    if !preview.staying.is_empty() {
        let group = adw::PreferencesGroup::builder()
            .title("Staying Put")
            .build();
        for (path, why) in &preview.staying {
            group.add(&text_row(&rel(path), &format!("{why:?}")));
        }
        page.add(&group);
    }
    if !preview.emptied.is_empty() {
        let group = adw::PreferencesGroup::builder()
            .title("Folders Left Empty")
            .description("Listed only; nothing deletes them.")
            .build();
        for path in &preview.emptied {
            group.add(&text_row(&rel(path), ""));
        }
        page.add(&group);
    }
    apply_button.set_sensitive(!preview.moves.is_empty());

    let preview = RefCell::new(Some(preview));
    let weak_dialog = dialog.downgrade();
    let app_for_apply = Rc::clone(app);
    apply_button.connect_clicked(move |_| {
        let Some(preview) = preview.borrow_mut().take() else {
            return;
        };
        if let Some(dialog) = weak_dialog.upgrade() {
            dialog.close();
        }
        let options = ApplyOptions {
            preserve_mtime: false,
            label: label.clone(),
            undoes: undoes.clone(),
        };
        let app = Rc::clone(&app_for_apply);
        glib::spawn_future_local(async move {
            app.set_busy(true);
            let result = runtime::blocking(move || {
                let journal = Journal::open(journal_dir()).map_err(|e| e.to_string())?;
                Ok::<_, String>(apply_renames(&preview, &journal, &options))
            })
            .await;
            app.set_busy(false);
            match result {
                Ok(report) => {
                    let failed = report.moves.len() - report.moved();
                    let mut message = format!(
                        "Moved {} file{}",
                        report.moved(),
                        if report.moved() == 1 { "" } else { "s" }
                    );
                    if failed > 0 {
                        let _ = write!(message, "; {failed} not moved");
                    }
                    if let Some(error) = &report.stopped {
                        let _ = write!(message, "; stopped: {error}");
                    }
                    app.toast(&message);
                }
                Err(error) => {
                    app.toast(&format!("Nothing moved: the undo journal failed: {error}"));
                }
            }
            app.rescan().await;
        });
    });
    dialog.present(Some(&app.window));
}
