//! The main window: track list, search, editor pane, and the state they share.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib, pango};
use tagger_core::Field;
use tagger_core::changeset::{ApplyReport, Changeset, FileOutcome};
use tagger_core::library::{Library, ScanProgress, Track, cache_file_name};
use tagger_core::store::LoftyStore;
use tagger_mb::musicbrainz::MusicBrainz;
use tagger_mb::{AllowList, DiskCache, Http};

use crate::editor::Editor;
use crate::{review, runtime, tools};

/// How long MusicBrainz responses are kept on disk.
const MUSICBRAINZ_CACHE_TTL: Duration = Duration::from_hours(7 * 24);

/// Where the undo journal lives: `$XDG_DATA_HOME/taggertuned/journal` (inside the
/// Flatpak, the app's own data folder).
pub(crate) fn journal_dir() -> PathBuf {
    glib::user_data_dir().join("taggertuned").join("journal")
}

/// Where a library's scan is cached, so reopening it only re-reads changed files.
fn library_cache(root: &Path) -> Option<PathBuf> {
    let dir = glib::user_cache_dir().join("taggertuned").join("library");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(cache_file_name(root)))
}

/// One row of the track list.
pub(crate) struct Row {
    pub(crate) path: PathBuf,
    /// File (relative to the root), title, artist, album, disc-track.
    cells: [String; 5],
    /// The cells in lower case, for search.
    haystack: String,
}

impl Row {
    fn new(root: &Path, track: &Track) -> Self {
        let tags = &track.tags.tags;
        let first = |field| tags.first(field).unwrap_or_default().to_owned();
        let number = match (tags.first(Field::Disc), tags.first(Field::Track)) {
            (Some(disc), Some(track)) => format!("{disc}-{track:0>2}"),
            (None, Some(track)) => format!("{track:0>2}"),
            _ => String::new(),
        };
        let file = track
            .path
            .strip_prefix(root)
            .unwrap_or(&track.path)
            .display()
            .to_string();
        let cells = [
            file,
            first(Field::Title),
            first(Field::Artist),
            first(Field::Album),
            number,
        ];
        let haystack = cells.join("\n").to_lowercase();
        Self {
            path: track.path.clone(),
            cells,
            haystack,
        }
    }
}

/// What to do with the pending edits once a preview has been applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum After {
    /// The preview was the pending edits: drop them for every file that was written.
    Save,
    /// The preview came from elsewhere (MusicBrainz, templates, undo).
    Refresh,
}

/// The window and everything it shows.
#[derive(Debug)]
pub(crate) struct App {
    pub(crate) window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    title: adw::WindowTitle,
    stack: gtk::Stack,
    rows: gio::ListStore,
    selection: gtk::MultiSelection,
    progress: gtk::ProgressBar,
    pub(crate) editor: Editor,
    pub(crate) library: RefCell<Option<Library>>,
    pub(crate) pending: RefCell<Changeset>,
    markers: RefCell<HashMap<PathBuf, glib::WeakRef<gtk::Label>>>,
    busy: Cell<bool>,
    musicbrainz: OnceCell<MusicBrainz>,
}

thread_local! {
    /// The open windows' state. GTK runs on one thread, so this is the main thread's.
    static OPEN: RefCell<Vec<Rc<App>>> = const { RefCell::new(Vec::new()) };
}

/// Build and show the main window.
pub(crate) fn activate(application: &adw::Application, folder: Option<PathBuf>) {
    if let Some(window) = application.active_window() {
        window.present();
        return;
    }
    let app = build(application);
    connect(&app);
    app.update_state();
    // Signal handlers hold only weak handles, so the window's state is kept here until the
    // window goes away.
    OPEN.with(|open| open.borrow_mut().push(Rc::clone(&app)));
    app.window.connect_destroy(|window| {
        OPEN.with(|open| open.borrow_mut().retain(|app| &app.window != window));
    });
    app.window.present();
    if let Some(folder) = folder {
        let folder = std::path::absolute(&folder).unwrap_or(folder);
        glib::spawn_future_local(async move { app.open(folder).await });
    }
}

fn build(application: &adw::Application) -> Rc<App> {
    let title = adw::WindowTitle::new("TaggerTuned", "");
    let header = adw::HeaderBar::builder().title_widget(&title).build();

    let open = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Open a Folder (Ctrl+O)")
        .action_name("win.open")
        .build();
    header.pack_start(&open);
    header.pack_start(
        &gtk::Button::builder()
            .icon_name("document-open-recent-symbolic")
            .tooltip_text("History and Undo (Ctrl+H)")
            .action_name("win.history")
            .build(),
    );

    let menu = gio::Menu::new();
    let tools = gio::Menu::new();
    tools.append(Some("Tags from File Names…"), Some("win.tags-from-names"));
    tools.append(Some("Rename Files from Tags…"), Some("win.rename"));
    tools.append(Some("Match on MusicBrainz…"), Some("win.match"));
    menu.append_section(None, &tools);
    let other = gio::Menu::new();
    other.append(Some("History and Undo…"), Some("win.history"));
    other.append(Some("Rescan Folder"), Some("win.rescan"));
    other.append(Some("About TaggerTuned"), Some("win.about"));
    menu.append_section(None, &other);
    header.pack_end(
        &gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Main Menu")
            .build(),
    );
    let save = gtk::Button::builder()
        .label("Save")
        .tooltip_text("Review and Write the Changes (Ctrl+S)")
        .action_name("win.save")
        .css_classes(["suggested-action"])
        .build();
    let discard = gtk::Button::builder()
        .label("Discard")
        .tooltip_text("Forget the Unsaved Changes")
        .action_name("win.discard")
        .build();
    let musicbrainz = gtk::Button::builder()
        .label("MusicBrainz")
        .tooltip_text("Match the Selected Album on MusicBrainz (Ctrl+M)")
        .action_name("win.match")
        .build();
    header.pack_end(&save);
    header.pack_end(&discard);
    header.pack_end(&musicbrainz);

    // Track list.
    let rows = gio::ListStore::new::<glib::BoxedAnyObject>();
    let search_text = Rc::new(RefCell::new(String::new()));
    let filter = {
        let search_text = Rc::clone(&search_text);
        gtk::CustomFilter::new(move |item| {
            let needle = search_text.borrow();
            needle.is_empty()
                || item
                    .downcast_ref::<glib::BoxedAnyObject>()
                    .is_some_and(|row| row.borrow::<Row>().haystack.contains(needle.as_str()))
        })
    };
    let filtered = gtk::FilterListModel::new(Some(rows.clone()), Some(filter.clone()));
    let selection = gtk::MultiSelection::new(Some(filtered));
    let list = gtk::ColumnView::builder()
        .model(&selection)
        .show_column_separators(true)
        .css_classes(["data-table"])
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .build();
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search file names, titles, artists and albums")
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    {
        let filter = filter.clone();
        search.connect_search_changed(move |entry| {
            *search_text.borrow_mut() = entry.text().trim().to_lowercase();
            filter.changed(gtk::FilterChange::Different);
        });
    }
    let progress = gtk::ProgressBar::builder()
        .show_text(true)
        .visible(false)
        .margin_start(6)
        .margin_end(6)
        .margin_bottom(6)
        .build();
    let left = gtk::Box::new(gtk::Orientation::Vertical, 0);
    left.append(&search);
    left.append(&scroller);
    left.append(&progress);

    let editor = Editor::new();
    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&left)
        .end_child(editor.widget())
        .resize_start_child(true)
        .resize_end_child(false)
        .shrink_end_child(false)
        .position(760)
        .build();

    let empty = adw::StatusPage::builder()
        .icon_name("folder-music-symbolic")
        .title("Open a Music Folder")
        .description(
            "TaggerTuned reads every track under the folder. Nothing is written until you \
             review it, and every write can be undone.",
        )
        .child(
            &gtk::Button::builder()
                .label("Open Folder…")
                .halign(gtk::Align::Center)
                .action_name("win.open")
                .css_classes(["pill", "suggested-action"])
                .build(),
        )
        .build();
    let stack = gtk::Stack::new();
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&paned, Some("library"));

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&stack));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&toasts));

    let window = adw::ApplicationWindow::builder()
        .application(application)
        .title("TaggerTuned")
        .default_width(1400)
        .default_height(860)
        .content(&view)
        .build();

    let app = Rc::new(App {
        window,
        toasts,
        title,
        stack,
        rows,
        selection,
        progress,
        editor,
        library: RefCell::new(None),
        pending: RefCell::new(Changeset::new()),
        markers: RefCell::new(HashMap::new()),
        busy: Cell::new(false),
        musicbrainz: OnceCell::new(),
    });
    add_columns(&app, &list);
    app
}

fn add_columns(app: &Rc<App>, list: &gtk::ColumnView) {
    // A narrow first column marks files with unsaved changes.
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
        if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
            item.set_child(Some(
                &gtk::Label::builder()
                    .css_classes(["accent"])
                    .tooltip_text("Unsaved changes")
                    .build(),
            ));
        }
    });
    let weak = Rc::downgrade(app);
    factory.connect_bind(move |_, item| {
        let Some(app) = weak.upgrade() else { return };
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(label), Some(row)) = (
            item.child().and_downcast::<gtk::Label>(),
            item.item().and_downcast::<glib::BoxedAnyObject>(),
        ) else {
            return;
        };
        let path = row.borrow::<Row>().path.clone();
        label.set_text(if app.is_pending(&path) { "●" } else { "" });
        app.markers.borrow_mut().insert(path, label.downgrade());
    });
    let weak = Rc::downgrade(app);
    factory.connect_unbind(move |_, item| {
        let Some(app) = weak.upgrade() else { return };
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        if let Some(row) = item.item().and_downcast::<glib::BoxedAnyObject>() {
            app.markers.borrow_mut().remove(&row.borrow::<Row>().path);
        }
    });
    list.append_column(&gtk::ColumnViewColumn::new(None, Some(factory)));

    for (index, (title, width)) in [
        ("File", 260),
        ("Title", 200),
        ("Artist", 160),
        ("Album", 180),
        ("#", 50),
    ]
    .into_iter()
    .enumerate()
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            if let Some(item) = item.downcast_ref::<gtk::ListItem>() {
                item.set_child(Some(
                    &gtk::Label::builder()
                        .xalign(0.0)
                        .ellipsize(pango::EllipsizeMode::End)
                        .build(),
                ));
            }
        });
        factory.connect_bind(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            if let (Some(label), Some(row)) = (
                item.child().and_downcast::<gtk::Label>(),
                item.item().and_downcast::<glib::BoxedAnyObject>(),
            ) {
                let row = row.borrow::<Row>();
                label.set_text(&row.cells[index]);
                label.set_tooltip_text(Some(&row.cells[index]));
            }
        });
        let column = gtk::ColumnViewColumn::builder()
            .title(title)
            .factory(&factory)
            .resizable(true)
            .fixed_width(width)
            .expand(index < 4)
            .build();
        list.append_column(&column);
    }
}

fn connect(app: &Rc<App>) {
    let weak = Rc::downgrade(app);
    app.selection.connect_selection_changed(move |_, _, _| {
        if let Some(app) = weak.upgrade() {
            app.editor.show(&app);
        }
    });
    let weak = Rc::downgrade(app);
    app.selection.connect_items_changed(move |_, _, _, _| {
        if let Some(app) = weak.upgrade() {
            app.editor.show(&app);
        }
    });
    app.editor.connect(app);

    action(app, "open", Some("<Control>o"), |app| {
        let app = Rc::clone(app);
        glib::spawn_future_local(async move {
            if !app.confirm_discard().await {
                return;
            }
            let dialog = gtk::FileDialog::builder()
                .title("Open a Music Folder")
                .modal(true)
                .build();
            let Ok(folder) = dialog.select_folder_future(Some(&app.window)).await else {
                return;
            };
            match folder.path() {
                Some(root) => app.open(root).await,
                None => app.toast("That folder isn't on this computer"),
            }
        });
    });
    action(app, "save", Some("<Control>s"), save);
    action(app, "discard", None, |app| {
        let paths = app.pending_paths();
        *app.pending.borrow_mut() = Changeset::new();
        app.pending_changed(&paths);
        app.editor.show(app);
    });
    action(app, "rescan", Some("F5"), |app| {
        let app = Rc::clone(app);
        glib::spawn_future_local(async move { app.rescan().await });
    });
    action(app, "match", Some("<Control>m"), tools::match_album);
    action(app, "tags-from-names", None, tools::tags_from_names);
    action(app, "rename", None, tools::rename_from_tags);
    action(app, "history", Some("<Control>h"), tools::history);
    action(app, "about", None, |app| {
        let about = adw::AboutDialog::builder()
            .application_name("TaggerTuned")
            .application_icon(crate::APP_ID)
            .developer_name("TaggerTuned contributors")
            .version(tagger_core::VERSION)
            .license_type(gtk::License::MitX11)
            .comments("A music tagger with MusicBrainz lookups, reviewable changes and undo.")
            .build();
        about.add_credit_section(
            Some("Based on"),
            &["Nickvision Tagger by Nicholas Logozzo https://github.com/NickvisionApps/Tagger"],
        );
        about.present(Some(&app.window));
    });

    let weak = Rc::downgrade(app);
    app.window.connect_close_request(move |window| {
        let Some(app) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if app.pending.borrow().is_empty() {
            return glib::Propagation::Proceed;
        }
        let window = window.clone();
        glib::spawn_future_local(async move {
            if app.confirm_discard().await {
                *app.pending.borrow_mut() = Changeset::new();
                window.close();
            }
        });
        glib::Propagation::Stop
    });
}

/// Add a window action `win.<name>`, with an optional shortcut.
fn action(app: &Rc<App>, name: &str, accel: Option<&str>, run: impl Fn(&Rc<App>) + 'static) {
    let action = gio::SimpleAction::new(name, None);
    let weak = Rc::downgrade(app);
    action.connect_activate(move |_, _| {
        if let Some(app) = weak.upgrade() {
            run(&app);
        }
    });
    app.window.add_action(&action);
    if let (Some(accel), Some(application)) = (accel, app.window.application()) {
        application.set_accels_for_action(&format!("win.{name}"), &[accel]);
    }
}

/// Preview the pending edits and open the review.
fn save(app: &Rc<App>) {
    let changes = app.pending.borrow().clone();
    if changes.is_empty() {
        return;
    }
    let app = Rc::clone(app);
    glib::spawn_future_local(async move {
        app.set_busy(true);
        let preview = runtime::blocking(move || changes.preview(&LoftyStore::new())).await;
        app.set_busy(false);
        review::changes(
            &app,
            "Save Changes",
            &[],
            preview,
            Some("Edit tags".to_owned()),
            None,
            After::Save,
        );
    });
}

impl App {
    /// Show a short message at the bottom of the window.
    pub(crate) fn toast(&self, message: &str) {
        self.toasts.add_toast(
            adw::Toast::builder()
                .title(message)
                .use_markup(false)
                .timeout(5)
                .build(),
        );
    }

    /// The library root, if a folder is open.
    pub(crate) fn root(&self) -> Option<PathBuf> {
        self.library.borrow().as_ref().map(|l| l.root().to_owned())
    }

    /// The selected tracks' paths, in list order.
    pub(crate) fn selected_paths(&self) -> Vec<PathBuf> {
        let selection = &self.selection;
        (0..selection.n_items())
            .filter(|&i| selection.is_selected(i))
            .filter_map(|i| selection.item(i).and_downcast::<glib::BoxedAnyObject>())
            .map(|row| row.borrow::<Row>().path.clone())
            .collect()
    }

    /// Files with unsaved edits.
    fn pending_paths(&self) -> Vec<PathBuf> {
        self.pending
            .borrow()
            .iter()
            .map(|(path, _)| path.to_owned())
            .collect()
    }

    fn is_pending(&self, path: &Path) -> bool {
        self.pending
            .borrow()
            .edits(path)
            .is_some_and(|edits| !edits.is_empty())
    }

    /// Update the markers and buttons after the pending edits for `paths` changed.
    pub(crate) fn pending_changed(&self, paths: &[PathBuf]) {
        let markers = self.markers.borrow();
        for path in paths {
            if let Some(label) = markers.get(path).and_then(glib::WeakRef::upgrade) {
                label.set_text(if self.is_pending(path) { "●" } else { "" });
            }
        }
        drop(markers);
        self.update_state();
    }

    /// Ask before throwing unsaved edits away. True if there are none, or the user agrees.
    pub(crate) async fn confirm_discard(&self) -> bool {
        let count = self.pending.borrow().change_count();
        if count == 0 {
            return true;
        }
        let dialog = adw::AlertDialog::new(
            Some("Discard Unsaved Changes?"),
            Some(&format!(
                "{count} unsaved change{} will be lost.",
                if count == 1 { "" } else { "s" }
            )),
        );
        dialog.add_responses(&[("cancel", "Cancel"), ("discard", "Discard")]);
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        dialog.choose_future(Some(&self.window)).await == "discard"
    }

    /// Tools that write on their own (templates, MusicBrainz, undo) need a folder, a
    /// selection where it matters, and no unsaved edits that their writes would collide
    /// with.
    pub(crate) fn ready_for_tool(&self, needs_selection: bool) -> bool {
        if self.busy.get() || self.library.borrow().is_none() {
            return false;
        }
        if !self.pending.borrow().is_empty() {
            self.toast("Save or discard your edits first");
            return false;
        }
        if needs_selection && self.selection.selection().is_empty() {
            self.toast("Select some tracks first");
            return false;
        }
        true
    }

    pub(crate) fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        self.update_state();
    }

    /// Refresh the title and which actions are available.
    fn update_state(&self) {
        let library = self.library.borrow();
        let changes = self.pending.borrow().change_count();
        let busy = self.busy.get();
        let subtitle = library.as_ref().map_or_else(String::new, |l| {
            let mut text = format!("{} · {} tracks", l.root().display(), l.len());
            if l.failures().len() > 0 {
                let _ = write!(text, " · {} unreadable", l.failures().len());
            }
            if changes > 0 {
                let _ = write!(
                    text,
                    " · {changes} unsaved change{}",
                    if changes == 1 { "" } else { "s" }
                );
            }
            text
        });
        self.title.set_subtitle(&subtitle);
        let open = library.is_some();
        for (name, enabled) in [
            ("open", !busy),
            ("save", !busy && changes > 0),
            ("discard", !busy && changes > 0),
            ("rescan", !busy && open),
            ("match", !busy && open),
            ("tags-from-names", !busy && open),
            ("rename", !busy && open),
            ("history", !busy),
        ] {
            if let Some(action) = self
                .window
                .lookup_action(name)
                .and_downcast::<gio::SimpleAction>()
            {
                action.set_enabled(enabled);
            }
        }
    }

    /// Read a folder (from the scan cache when there is one) and show it.
    async fn open(self: &Rc<Self>, root: PathBuf) {
        let cache = library_cache(&root);
        let result = self
            .with_progress(move |progress| {
                let store = LoftyStore::new();
                let cached = cache
                    .as_deref()
                    .and_then(|cache| Library::load(cache, root.clone()).ok());
                let result = match cached {
                    Some(mut library) => library
                        .rescan_with_progress(&store, progress)
                        .map(|_| library),
                    None => Library::scan_with_progress(&root, &store, progress),
                };
                if let (Ok(library), Some(cache)) = (&result, &cache) {
                    let _ = library.save(cache);
                }
                result
            })
            .await;
        match result {
            Ok(library) => {
                *self.pending.borrow_mut() = Changeset::new();
                *self.library.borrow_mut() = Some(library);
                self.stack.set_visible_child_name("library");
                self.reload_rows();
            }
            Err(error) => self.toast(&format!("Couldn't read the folder: {error}")),
        }
    }

    /// Re-read files changed on disk since the last scan.
    pub(crate) async fn rescan(self: &Rc<Self>) {
        let Some(mut library) = self.library.borrow_mut().take() else {
            return;
        };
        let cache = library_cache(library.root());
        let (library, result) = self
            .with_progress(move |progress| {
                let result = library.rescan_with_progress(&LoftyStore::new(), progress);
                if let (Ok(_), Some(cache)) = (&result, &cache) {
                    let _ = library.save(cache);
                }
                (library, result)
            })
            .await;
        *self.library.borrow_mut() = Some(library);
        if let Err(error) = result {
            self.toast(&format!("Couldn't rescan: {error}"));
        }
        self.reload_rows();
    }

    /// Run a scan on a worker thread, with the progress bar showing how far it got.
    async fn with_progress<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut dyn FnMut(ScanProgress<'_>) -> ControlFlow<()>) -> T + Send + 'static,
    ) -> T {
        self.set_busy(true);
        let done = Arc::new(AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        self.progress.set_fraction(0.0);
        self.progress.set_text(Some("Finding files…"));
        self.progress.set_visible(true);
        let ticker = {
            let (done, total, bar) = (Arc::clone(&done), Arc::clone(&total), self.progress.clone());
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let (done, total) = (done.load(Ordering::Relaxed), total.load(Ordering::Relaxed));
                if total > 0 {
                    #[allow(clippy::cast_precision_loss)]
                    bar.set_fraction(done as f64 / total as f64);
                    bar.set_text(Some(&format!("Reading tags: {done} of {total}")));
                }
                glib::ControlFlow::Continue
            })
        };
        let output = runtime::blocking(move || {
            let mut progress = |p: ScanProgress<'_>| {
                done.store(p.done, Ordering::Relaxed);
                total.store(p.total, Ordering::Relaxed);
                ControlFlow::Continue(())
            };
            work(&mut progress)
        })
        .await;
        ticker.remove();
        self.progress.set_visible(false);
        self.set_busy(false);
        output
    }

    /// Rebuild the track list from the library, keeping the selection.
    pub(crate) fn reload_rows(self: &Rc<Self>) {
        let keep: HashSet<PathBuf> = self.selected_paths().into_iter().collect();
        let objects: Vec<glib::BoxedAnyObject> = self
            .library
            .borrow()
            .iter()
            .flat_map(|library| {
                library
                    .tracks()
                    .map(|track| glib::BoxedAnyObject::new(Row::new(library.root(), track)))
            })
            .collect();
        self.markers.borrow_mut().clear();
        self.rows.remove_all();
        self.rows.extend_from_slice(&objects);
        let count = self.selection.n_items();
        let selected = gtk::Bitset::new_empty();
        for i in 0..count {
            if let Some(row) = self
                .selection
                .item(i)
                .and_downcast::<glib::BoxedAnyObject>()
                && keep.contains(&row.borrow::<Row>().path)
            {
                selected.add(i);
            }
        }
        self.selection
            .set_selection(&selected, &gtk::Bitset::new_range(0, count));
        self.editor.show(self);
        self.update_state();
    }

    /// After a preview was applied: say what happened, re-read the files written, and drop
    /// the pending edits that were saved.
    pub(crate) fn applied(
        self: &Rc<Self>,
        report: &ApplyReport,
        after: After,
        unchanged: &[PathBuf],
    ) {
        let paths: Vec<PathBuf> = report.files.iter().map(|(p, _)| p.clone()).collect();
        if let Some(library) = self.library.borrow_mut().as_mut() {
            library.refresh(&LoftyStore::new(), paths.iter().map(PathBuf::as_path));
        }
        if after == After::Save {
            let mut pending = self.pending.borrow_mut();
            for (path, outcome) in &report.files {
                if matches!(outcome, FileOutcome::Applied { .. }) {
                    pending.discard_file(path);
                }
            }
            for path in unchanged {
                pending.discard_file(path);
            }
        }
        let mut message = format!(
            "Wrote {} file{}",
            report.applied(),
            if report.applied() == 1 { "" } else { "s" }
        );
        if report.conflicts() > 0 {
            let _ = write!(
                message,
                "; {} changed on disk since the preview and were skipped",
                report.conflicts()
            );
        }
        if report.failed() > 0 {
            let _ = write!(message, "; {} failed", report.failed());
        }
        if let Some(error) = &report.stopped {
            let _ = write!(message, "; stopped: {error}");
        }
        if report.cancelled {
            message.push_str("; cancelled");
        }
        self.toast(&message);
        for (path, outcome) in &report.files {
            if let FileOutcome::Failed(error) = outcome {
                eprintln!("taggertuned: {}: {error}", path.display());
            }
        }
        self.reload_rows();
    }

    /// The MusicBrainz client, made on first use. Responses are cached on disk for a week.
    pub(crate) fn musicbrainz(&self) -> Result<MusicBrainz, String> {
        if let Some(client) = self.musicbrainz.get() {
            return Ok(client.clone());
        }
        let _runtime = runtime::enter();
        let http = Http::new(AllowList::metadata_services()).map_err(|e| e.to_string())?;
        let mut builder = MusicBrainz::builder(http);
        if let Some(cache) = DiskCache::default_dir("musicbrainz")
            .and_then(|dir| DiskCache::open(dir, MUSICBRAINZ_CACHE_TTL).ok())
        {
            builder = builder.cache(cache);
        }
        let client = builder.build();
        let _ = self.musicbrainz.set(client.clone());
        Ok(client)
    }
}
