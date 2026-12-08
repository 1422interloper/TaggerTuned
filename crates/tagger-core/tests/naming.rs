//! Naming on real files: tags read from file names through a changeset, and files moved
//! from their tags, with sidecars and folder files following, then undone.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, entries, fixture_path};
use tagger_core::changeset::{
    ApplyOptions, BatchId, Journal, MoveKind, MoveOutcome, RenamePreview, Source, apply,
    apply_renames,
};
use tagger_core::library::Library;
use tagger_core::naming::{self, NameRules, RenderError, Template};
use tagger_core::store::{LoftyStore, TagStore};
use tagger_core::{Field, TagEdits};

/// A FLAC fixture at `rel` under `root`, tagged with `fields`.
fn track(root: &Path, rel: &str, fields: &[(Field, &str)]) -> PathBuf {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(fixture_path("silence.flac"), &path).unwrap();
    let mut edits = TagEdits::new();
    for (field, value) in fields {
        edits = edits.set(*field, [*value]);
    }
    LoftyStore.write(&path, &edits).unwrap();
    path
}

fn album(root: &Path, folder: &str, n: u32, title: &str) -> PathBuf {
    track(
        root,
        &format!("{folder}/track{n}.flac"),
        &[
            (Field::AlbumArtist, "AC/DC"),
            (Field::Album, "Back in Black"),
            (Field::Date, "1980-07-25"),
            (Field::Track, &n.to_string()),
            (Field::Title, title),
        ],
    )
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// The template, run again over the library, has nothing left to move.
fn nothing_more_to_do(template: &Template, lib_root: &Path) {
    let lib = Library::scan(lib_root, &LoftyStore).unwrap();
    let files = lib.tracks().map(|t| (t.path.as_path(), &t.tags));
    let (again, _) = naming::renames(
        template,
        lib_root,
        files,
        NameRules::default(),
        Source::Manual,
    );
    assert!(again.preview().is_empty());
}

/// Undo a rename batch of `count` moves, cleanly, and check it's marked undone.
fn undo_moves(journal: &Journal, batch: &BatchId, count: usize) {
    let plan = journal.undo_plan(batch, &LoftyStore).unwrap();
    assert!(plan.move_conflicts.is_empty() && plan.interrupted_moves.is_empty());
    assert_eq!(plan.renames.len(), count);
    let preview = plan.renames.preview();
    assert!(preview.refused.is_empty(), "{:?}", preview.refused);
    assert_eq!(preview.moves.len(), count, "nothing extra follows on undo");
    let undone = apply_renames(
        &preview,
        journal,
        &ApplyOptions {
            undoes: Some(batch.clone()),
            ..ApplyOptions::default()
        },
    );
    assert_eq!(undone.moved(), count);
    let history = journal.batches().unwrap();
    let original = history.iter().find(|b| &b.id == batch).unwrap();
    assert_eq!(original.files, count);
    assert!(original.undone_by.is_some());
}

#[test]
fn tags_read_from_names_apply_and_undo() {
    let root = TempDir::new();
    let journal = Journal::open(root.0.join(".journal")).unwrap();
    let one = track(
        &root.0,
        "Artist - 01 - First.flac",
        &[(Field::Title, "old")],
    );
    let two = track(&root.0, "Artist - xx - Second.flac", &[]);

    let template: Template = "%artist% - %track% - %title%".parse().unwrap();
    let lib = Library::scan(&root.0, &LoftyStore).unwrap();
    let files = lib.tracks().map(|t| (t.path.as_path(), &t.tags));
    let (changes, failures) = naming::tags_from_names(&template, files, Source::Manual).unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, two);

    let report = apply(
        &changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    assert_eq!(report.applied(), 1);
    let tags = LoftyStore.read(&one).unwrap().tags;
    assert_eq!(tags.first(Field::Artist), Some("Artist"));
    assert_eq!(tags.first(Field::Track), Some("1"));
    assert_eq!(tags.first(Field::Title), Some("First"));

    let batch = report.batch.unwrap();
    let plan = journal.undo_plan(&batch, &LoftyStore).unwrap();
    assert!(plan.renames.is_empty());
    let undone = apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions {
            undoes: Some(batch),
            ..ApplyOptions::default()
        },
    );
    assert_eq!(undone.applied(), 1);
    assert_eq!(
        LoftyStore.read(&one).unwrap().tags.first(Field::Title),
        Some("old")
    );
}

#[test]
fn files_move_from_tags_and_back() {
    let root = TempDir::new();
    let journal = Journal::open(root.0.join(".journal")).unwrap();
    let lib_root = root.0.join("lib");
    let one = album(&lib_root, "incoming", 1, "Hells Bells");
    let two = album(&lib_root, "incoming", 2, "Shoot to Thrill");
    fs::write(lib_root.join("incoming/track1.lrc"), "[00:01]la").unwrap();
    fs::write(lib_root.join("incoming/cover.jpg"), "jpeg").unwrap();
    fs::write(lib_root.join("incoming/rip.log"), "log").unwrap();
    let untagged = track(&lib_root, "loose/x.flac", &[(Field::Title, "x")]);
    let audio_before = fs::read(&one).unwrap();

    let template: Template = "%albumartist%/%year% - %album%/%track% %title%"
        .parse()
        .unwrap();
    let lib = Library::scan(&lib_root, &LoftyStore).unwrap();
    let files = lib.tracks().map(|t| (t.path.as_path(), &t.tags));
    let (renames, failures) = naming::renames(
        &template,
        &lib_root,
        files,
        NameRules::default(),
        Source::Manual,
    );
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, untagged);
    assert!(matches!(failures[0].1, RenderError::Missing(_)));

    let preview = renames.preview();
    let new_dir = lib_root.join("AC_DC/1980 - Back in Black");
    let planned: Vec<(String, MoveKind)> = preview
        .moves
        .iter()
        .map(|m| (rel(&lib_root, &m.to), m.kind))
        .collect();
    assert_eq!(
        planned,
        [
            (
                "AC_DC/1980 - Back in Black/01 Hells Bells.flac".into(),
                MoveKind::Track
            ),
            (
                "AC_DC/1980 - Back in Black/02 Shoot to Thrill.flac".into(),
                MoveKind::Track
            ),
            (
                "AC_DC/1980 - Back in Black/01 Hells Bells.lrc".into(),
                MoveKind::Sidecar
            ),
            (
                "AC_DC/1980 - Back in Black/cover.jpg".into(),
                MoveKind::FolderFile
            ),
            (
                "AC_DC/1980 - Back in Black/rip.log".into(),
                MoveKind::FolderFile
            ),
        ]
    );
    assert!(preview.refused.is_empty() && preview.staying.is_empty());
    assert_eq!(preview.emptied, [lib_root.join("incoming")]);

    let report = apply_renames(&preview, &journal, &ApplyOptions::default());
    assert!(report.stopped.is_none());
    assert_eq!(report.moved(), 5);
    assert_eq!(
        entries(&new_dir),
        [
            "01 Hells Bells.flac",
            "01 Hells Bells.lrc",
            "02 Shoot to Thrill.flac",
            "cover.jpg",
            "rip.log"
        ]
    );
    assert!(
        entries(&lib_root.join("incoming")).is_empty(),
        "left, empty"
    );
    assert_eq!(
        fs::read(new_dir.join("01 Hells Bells.flac")).unwrap(),
        audio_before,
        "the file itself is untouched"
    );

    nothing_more_to_do(&template, &lib_root);
    undo_moves(&journal, &report.batch.unwrap(), 5);
    assert_eq!(
        entries(&lib_root.join("incoming")),
        [
            "cover.jpg",
            "rip.log",
            "track1.flac",
            "track1.lrc",
            "track2.flac"
        ]
    );
    assert!(two.exists());
    assert!(entries(&new_dir).is_empty());
}

#[test]
fn renames_in_place_never_overwrite() {
    let root = TempDir::new();
    let journal = Journal::open(root.0.join(".journal")).unwrap();
    let one = album(&root.0, "a", 1, "Same");
    let two = album(&root.0, "a", 2, "Same");
    let taken = album(&root.0, "a", 3, "Taken");
    fs::write(root.0.join("a/Taken.flac"), "someone else's file").unwrap();
    fs::write(root.0.join("a/cover.jpg"), "jpeg").unwrap();

    // No folders: each file is renamed where it is, and the folder's files stay.
    let template: Template = "%title%".parse().unwrap();
    let lib = Library::scan(&root.0, &LoftyStore).unwrap();
    let files = lib
        .tracks()
        .filter(|t| t.path.parent() == Some(root.0.join("a").as_path()))
        .map(|t| (t.path.as_path(), &t.tags));
    let (renames, _) = naming::renames(
        &template,
        &root.0,
        files,
        NameRules::default(),
        Source::Manual,
    );
    let preview: RenamePreview = renames.preview();
    assert!(preview.moves.is_empty());
    let refused: Vec<&Path> = preview
        .refused
        .iter()
        .map(|(f, _, _)| f.as_path())
        .collect();
    assert_eq!(refused, [one.as_path(), two.as_path(), taken.as_path()]);
    assert!(preview.staying.is_empty());

    // Something appears at the target after the preview: the move is skipped.
    let solo = album(&root.0, "b", 1, "Solo");
    let lib = Library::scan(&root.0, &LoftyStore).unwrap();
    let files = lib
        .tracks()
        .filter(|t| t.path == solo)
        .map(|t| (t.path.as_path(), &t.tags));
    let (renames, _) = naming::renames(
        &template,
        &root.0,
        files,
        NameRules::default(),
        Source::Manual,
    );
    let preview = renames.preview();
    assert_eq!(preview.moves.len(), 1);
    fs::write(root.0.join("b/Solo.flac"), "raced").unwrap();
    let report = apply_renames(&preview, &journal, &ApplyOptions::default());
    assert!(matches!(report.moves[0].1, MoveOutcome::Changed));
    assert!(report.batch.is_none(), "nothing moved, nothing journalled");
    assert_eq!(fs::read(root.0.join("b/Solo.flac")).unwrap(), b"raced");
    assert!(solo.exists());
}
