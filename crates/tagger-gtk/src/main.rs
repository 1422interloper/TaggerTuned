//! Desktop front end: a libadwaita window over `tagger-core`.
//!
//! This is the baseline prototype: open a folder, browse and search its tracks, edit tags
//! across a multi-selection (`<keep>` where values differ), review every change before it's
//! written, undo from history, file names ↔ tags by template, and match an album against
//! MusicBrainz. Every write goes through a changeset preview and the undo journal.

// Building a widget tree is one long, flat sequence of calls; splitting it into helpers
// only to satisfy a line count would scatter the layout across functions.
#![allow(clippy::too_many_lines)]

mod app;
mod editor;
mod review;
mod runtime;
mod tools;

use adw::prelude::*;

/// The application ID, also the Flatpak ID.
const APP_ID: &str = "io.interloper.TaggerTuned";

fn main() -> gtk::glib::ExitCode {
    // `taggertuned <folder>` opens that folder straight away. GTK gets only the program
    // name, so it doesn't try to treat the folder as a file to open.
    let mut args = std::env::args_os();
    let program = args.next().unwrap_or_default();
    let folder = args.next().map(std::path::PathBuf::from);
    let application = adw::Application::builder().application_id(APP_ID).build();
    application.connect_activate(move |application| app::activate(application, folder.clone()));
    application.run_with_args(&[program.to_string_lossy()])
}
