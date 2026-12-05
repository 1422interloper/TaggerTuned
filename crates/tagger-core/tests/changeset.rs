//! The changeset flow against real files: preview, apply, journal, undo.

mod common;

use std::fs;
use std::ops::ControlFlow;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{Scratch, TempDir, entries};
use lofty::config::WriteOptions;
use lofty::iff::wav::RiffInfoList;
use lofty::tag::TagExt;
use tagger_core::changeset::{
    ApplyOptions, BatchId, Changeset, FileOutcome, Journal, Source, apply, apply_with_progress,
};
use tagger_core::store::{LoftyStore, TagStore};
use tagger_core::{CustomKey, Field, TagEdits, TagKey};

fn tag(path: &Path, edits: &TagEdits) {
    LoftyStore.write(path, edits).unwrap();
}

fn first(path: &Path, field: Field) -> Option<String> {
    LoftyStore
        .read(path)
        .unwrap()
        .tags
        .first(field)
        .map(str::to_owned)
}

fn album_changes(path: &Path) -> Changeset {
    let mut changes = Changeset::new();
    changes
        .set(path, Field::Album, ["New"], Source::Manual)
        .set(path, Field::Genre, ["Rock"], Source::Assistant)
        .set(path, Field::Title, ["T"], Source::Manual);
    changes
}

#[test]
fn apply_journals_the_batch_and_undo_restores_it() {
    let flac = Scratch::copy_of("silence.flac");
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    tag(
        &flac.file,
        &TagEdits::new()
            .set(Field::Album, ["Old"])
            .set(Field::Title, ["T"]),
    );

    let preview = album_changes(&flac.file).preview(&LoftyStore);
    assert_eq!(
        preview.change_count(),
        2,
        "the title is already right:\n{preview}"
    );
    let options = ApplyOptions {
        label: Some("fix album".into()),
        ..ApplyOptions::default()
    };
    let report = apply(&preview, &LoftyStore, &journal, &options);
    assert!(report.stopped.is_none());
    assert_eq!(report.applied(), 1);
    let batch = report.batch.clone().unwrap();
    assert_eq!(
        entries(&flac.dir),
        ["silence.flac"],
        "no temporary file left"
    );
    assert_eq!(first(&flac.file, Field::Album).as_deref(), Some("New"));
    assert_eq!(first(&flac.file, Field::Genre).as_deref(), Some("Rock"));

    let batches = journal.batches().unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].id, batch);
    assert_eq!(batches[0].label.as_deref(), Some("fix album"));
    assert_eq!((batches[0].files, batches[0].interrupted), (1, 0));

    let plan = journal.undo_plan(&batch, &LoftyStore).unwrap();
    assert!(plan.conflicts.is_empty() && plan.unreadable.is_empty());
    assert_eq!(plan.changes.change_count(), 2);
    let undo = apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions {
            undoes: Some(batch.clone()),
            ..ApplyOptions::default()
        },
    );
    assert_eq!(undo.applied(), 1);
    assert_eq!(first(&flac.file, Field::Album).as_deref(), Some("Old"));
    assert_eq!(first(&flac.file, Field::Genre), None);

    let batches = journal.batches().unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].undoes.as_ref(), Some(&batch), "newest first");
    assert_eq!(batches[1].undone_by, undo.batch);
    let again = journal.undo_plan(&batch, &LoftyStore).unwrap();
    assert_eq!(again.already_undone_by, undo.batch);
    assert!(again.changes.is_empty(), "nothing left to restore");
}

#[test]
fn a_file_changed_after_the_preview_is_skipped_not_overwritten() {
    let flac = Scratch::copy_of("silence.flac");
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();

    let preview = album_changes(&flac.file).preview(&LoftyStore);
    tag(
        &flac.file,
        &TagEdits::new().set(Field::Album, ["Edited elsewhere"]),
    );

    let report = apply(&preview, &LoftyStore, &journal, &ApplyOptions::default());
    assert!(matches!(
        &report.files[0].1,
        FileOutcome::Conflict { keys } if keys == &[Field::Album.into()]
    ));
    assert!(report.batch.is_none());
    assert!(entries(&journal_dir.0).is_empty(), "nothing journaled");
    assert_eq!(
        first(&flac.file, Field::Album).as_deref(),
        Some("Edited elsewhere")
    );
    assert_eq!(first(&flac.file, Field::Genre), None);
}

#[test]
fn undo_leaves_fields_changed_since_the_batch() {
    let flac = Scratch::copy_of("silence.flac");
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let report = apply(
        &album_changes(&flac.file).preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    tag(&flac.file, &TagEdits::new().set(Field::Genre, ["Jazz"]));

    let plan = journal
        .undo_plan(report.batch.as_ref().unwrap(), &LoftyStore)
        .unwrap();
    assert_eq!(
        plan.conflicts,
        vec![(flac.file.clone(), vec![Field::Genre.into()])]
    );
    let restored: Vec<TagKey> = plan
        .changes
        .iter()
        .flat_map(|(_, f)| f.map(|(key, _)| key.clone()))
        .collect();
    assert_eq!(
        restored,
        [Field::Title.into(), Field::Album.into()],
        "genre is left as Jazz"
    );
}

/// A WAV with only RIFF INFO: the write carries its fields into a new ID3v2 tag. Undo
/// restores the edited field and leaves the carried ones, which held the same values.
#[test]
fn undo_after_a_carried_over_wav_write() {
    let wav = Scratch::copy_of("silence.wav");
    let mut info = RiffInfoList::new();
    info.insert("INAM".into(), "Old title".into());
    info.insert("IART".into(), "Artist".into());
    info.save_to_path(&wav.file, WriteOptions::default())
        .unwrap();
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();

    let mut changes = Changeset::new();
    changes.set(&wav.file, Field::Title, ["New title"], Source::Manual);
    let report = apply(
        &changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    assert!(matches!(&report.files[0].1, FileOutcome::Applied { notes } if !notes.is_empty()));

    let plan = journal
        .undo_plan(report.batch.as_ref().unwrap(), &LoftyStore)
        .unwrap();
    assert_eq!(plan.changes.change_count(), 1);
    apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    assert_eq!(first(&wav.file, Field::Title).as_deref(), Some("Old title"));
    assert_eq!(first(&wav.file, Field::Artist).as_deref(), Some("Artist"));
}

/// A crash between journaling a file and recording the result leaves a record with no
/// outcome, and maybe a half-written last line. Undo still works from the intended changes.
#[test]
fn undo_recovers_from_an_interrupted_batch() {
    let flac = Scratch::copy_of("silence.flac");
    tag(&flac.file, &TagEdits::new().set(Field::Album, ["Old"]));
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let path = flac.file.to_str().unwrap();
    let header = r#"{"type":"batch","version":1,"id":"1000-0001","created":1000}"#;
    let before = format!(
        r#"{{"type":"before","path":{path:?},"tags":{{"album":["Old"]}},"changes":{{"album":["New"]}}}}"#
    );
    fs::write(
        journal_dir.0.join("1000-0001.jsonl"),
        format!("{header}\n{before}\n{{\"type\":\"aft"),
    )
    .unwrap();
    let id: BatchId = "1000-0001".parse().unwrap();

    let summary = &journal.batches().unwrap()[0];
    assert_eq!((summary.files, summary.interrupted), (0, 1));

    // The write never happened: nothing to undo.
    assert!(
        journal
            .undo_plan(&id, &LoftyStore)
            .unwrap()
            .changes
            .is_empty()
    );
    // The write happened but wasn't recorded: undo restores the old value.
    tag(&flac.file, &TagEdits::new().set(Field::Album, ["New"]));
    let plan = journal.undo_plan(&id, &LoftyStore).unwrap();
    assert_eq!(plan.changes.change_count(), 1);
}

#[test]
fn nothing_is_written_when_the_journal_cannot_be() {
    let flac = Scratch::copy_of("silence.flac");
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    fs::set_permissions(&journal_dir.0, fs::Permissions::from_mode(0o500)).unwrap();

    let report = apply(
        &album_changes(&flac.file).preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    fs::set_permissions(&journal_dir.0, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(report.stopped.is_some());
    assert!(report.files.is_empty());
    assert_eq!(first(&flac.file, Field::Album), None);
}

#[test]
fn progress_is_reported_and_cancel_stops_before_the_next_file() {
    let a = Scratch::copy_of("silence.flac");
    let b = Scratch::copy_of("silence.flac");
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let mut changes = album_changes(&a.file);
    changes.merge(album_changes(&b.file));
    let preview = changes.preview(&LoftyStore);

    let mut seen = Vec::new();
    let report = apply_with_progress(
        &preview,
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
        |p| {
            seen.push((p.done, p.total));
            ControlFlow::Break(())
        },
    );
    assert_eq!(seen, [(1, 2)]);
    assert!(report.cancelled);
    assert_eq!(report.applied(), 1);
    let written = [&a.file, &b.file]
        .iter()
        .filter(|f| first(f, Field::Album).is_some())
        .count();
    assert_eq!(written, 1, "the second file was left alone");
}

/// Cleaning up junk custom tags is a changeset like any other, and undo brings them back.
#[test]
fn custom_tags_are_removed_and_restored_by_undo() {
    let flac = Scratch::copy_of("silence.flac");
    let uploader = CustomKey::new("UPLOADER").unwrap();
    let source = CustomKey::new("SOURCE").unwrap();
    tag(
        &flac.file,
        &TagEdits::new()
            .set_custom(uploader.clone(), ["someone"])
            .set_custom(source.clone(), ["WEB"]),
    );
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();

    let mut changes = Changeset::new();
    changes
        .remove(
            &flac.file,
            CustomKey::new("uploader").unwrap(),
            Source::Assistant,
        )
        .set(&flac.file, source.clone(), ["CD"], Source::Assistant);
    let preview = changes.preview(&LoftyStore);
    assert_eq!(preview.change_count(), 2, "{preview}");
    assert!(
        preview.to_string().contains("SOURCE: \"WEB\" → \"CD\""),
        "{preview}"
    );
    let report = apply(&preview, &LoftyStore, &journal, &ApplyOptions::default());
    assert_eq!(report.applied(), 1);
    let custom = LoftyStore.read(&flac.file).unwrap().custom();
    assert_eq!(custom.get(&uploader), None);
    assert_eq!(custom.get(&source), Some(&vec!["CD".to_owned()]));

    let plan = journal
        .undo_plan(report.batch.as_ref().unwrap(), &LoftyStore)
        .unwrap();
    apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    let custom = LoftyStore.read(&flac.file).unwrap().custom();
    assert_eq!(custom.get(&uploader), Some(&vec!["someone".to_owned()]));
    assert_eq!(custom.get(&source), Some(&vec!["WEB".to_owned()]));
}
