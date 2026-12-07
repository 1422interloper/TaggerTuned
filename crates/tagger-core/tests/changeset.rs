//! The changeset flow against real files: preview, apply, journal, undo.

mod common;

use std::fs;
use std::ops::ControlFlow;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{Scratch, TempDir, entries, png};
use lofty::config::WriteOptions;
use lofty::iff::wav::RiffInfoList;
use lofty::tag::TagExt;
use tagger_core::changeset::{
    ApplyOptions, BatchId, Changeset, FileOutcome, Journal, Source, apply, apply_with_progress,
};
use tagger_core::store::{LoftyStore, TagStore};
use tagger_core::{CustomKey, Field, Picture, PictureKind, TagEdits, TagKey};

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
        FileOutcome::Conflict { keys, pictures } if keys == &[Field::Album.into()] && pictures.is_empty()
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

fn front_cover(path: &Path) -> Vec<Picture> {
    LoftyStore
        .read_pictures(path)
        .unwrap()
        .into_iter()
        .filter(|(kind, _)| *kind == PictureKind::FrontCover)
        .map(|(_, p)| p)
        .collect()
}

/// Replacing an album's covers saves the old cover once, and undo puts it back, byte for
/// byte, in every file.
#[test]
fn replaced_covers_come_back_on_undo() {
    let old = Picture::from_image("", png(500, 500, 4000)).unwrap();
    let new = Picture::from_image("", png(1200, 1200, 9000)).unwrap();
    let tracks = [
        Scratch::copy_of("silence.flac"),
        Scratch::copy_of("silence.mp3"),
        Scratch::copy_of("silence.m4a"),
    ];
    for t in &tracks {
        tag(
            &t.file,
            &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![old.clone()]),
        );
    }
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();

    let mut changes = Changeset::new();
    for t in &tracks {
        changes.set_pictures(
            &t.file,
            PictureKind::FrontCover,
            vec![new.clone()],
            Source::MusicBrainz,
        );
    }
    let preview = changes.preview(&LoftyStore);
    assert_eq!(preview.change_count(), 3, "{preview}");
    assert!(
        preview
            .to_string()
            .contains("front cover: image/png, 4 KiB → image/png, 9 KiB"),
        "{preview}"
    );
    let report = apply(&preview, &LoftyStore, &journal, &ApplyOptions::default());
    assert_eq!(report.applied(), 3, "{:?}", report.files);
    for t in &tracks {
        assert_eq!(front_cover(&t.file), std::slice::from_ref(&new));
    }
    assert_eq!(
        entries(&journal_dir.0.join("pictures")),
        [old.hash().to_string()],
        "the old cover is saved once for the whole album"
    );

    let plan = journal
        .undo_plan(report.batch.as_ref().unwrap(), &LoftyStore)
        .unwrap();
    assert!(plan.picture_conflicts.is_empty() && plan.lost_pictures.is_empty());
    let undo = apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions {
            undoes: report.batch.clone(),
            ..ApplyOptions::default()
        },
    );
    assert_eq!(undo.applied(), 3);
    for t in &tracks {
        let restored = front_cover(&t.file);
        assert_eq!(restored, std::slice::from_ref(&old));
        assert_eq!(restored[0].data(), old.data());
    }
}

/// A cover changed again after the batch is a conflict, not overwritten; a removed cover
/// whose saved copy has gone can't be restored, and says so.
#[test]
fn cover_conflicts_and_lost_copies_are_reported() {
    let old = Picture::from_image("", png(300, 300, 1000)).unwrap();
    let other = Picture::from_image("", png(400, 400, 1000)).unwrap();
    let (a, b) = (
        Scratch::copy_of("silence.flac"),
        Scratch::copy_of("silence.flac"),
    );
    for t in [&a, &b] {
        tag(
            &t.file,
            &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![old.clone()]),
        );
    }
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let mut changes = Changeset::new();
    changes
        .remove_pictures(&a.file, PictureKind::FrontCover, Source::Assistant)
        .remove_pictures(&b.file, PictureKind::FrontCover, Source::Assistant);
    let preview = changes.preview(&LoftyStore);

    // Someone changes b's cover between the preview and applying it.
    tag(
        &b.file,
        &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![other.clone()]),
    );
    let report = apply(&preview, &LoftyStore, &journal, &ApplyOptions::default());
    assert_eq!(report.applied(), 1);
    let outcome = &report.files.iter().find(|(p, _)| *p == b.file).unwrap().1;
    assert!(
        matches!(
            outcome,
            FileOutcome::Conflict { pictures, .. } if pictures == &[PictureKind::FrontCover]
        ),
        "{outcome:?}"
    );
    assert!(front_cover(&a.file).is_empty());
    assert_eq!(front_cover(&b.file), std::slice::from_ref(&other));

    let batch = report.batch.unwrap();
    // Now a gets a cover again, so undoing the removal would overwrite it.
    tag(
        &a.file,
        &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![other.clone()]),
    );
    let plan = journal.undo_plan(&batch, &LoftyStore).unwrap();
    assert!(plan.changes.is_empty());
    assert_eq!(
        plan.picture_conflicts,
        [(a.file.clone(), vec![PictureKind::FrontCover])]
    );

    // With a's cover gone again but the saved copy deleted, nothing can be restored.
    tag(
        &a.file,
        &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![]),
    );
    fs::remove_dir_all(journal_dir.0.join("pictures")).unwrap();
    let plan = journal.undo_plan(&batch, &LoftyStore).unwrap();
    assert!(plan.changes.is_empty());
    assert_eq!(
        plan.lost_pictures,
        [(a.file.clone(), PictureKind::FrontCover)]
    );
}

/// A file whose only picture is untyped ("Other") shows it as the cover. Replacing the
/// cover through `set_cover` leaves just the new front cover, and undo brings the untyped
/// original back.
#[test]
fn set_cover_replaces_an_untyped_cover() {
    let untyped = Picture::from_image("", png(300, 300, 800)).unwrap();
    let new = Picture::from_image("", png(600, 600, 1600)).unwrap();
    let flac = Scratch::copy_of("silence.flac");
    tag(
        &flac.file,
        &TagEdits::new().set_pictures(PictureKind::Other, vec![untyped.clone()]),
    );
    let current = LoftyStore.read(&flac.file).unwrap();
    assert_eq!(current.cover().map(|c| c.kind), Some(PictureKind::Other));

    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let mut changes = Changeset::new();
    changes.set_cover(&flac.file, &current, Some(new.clone()), Source::Manual);
    let preview = changes.preview(&LoftyStore);
    assert_eq!(preview.change_count(), 2, "{preview}");
    let report = apply(&preview, &LoftyStore, &journal, &ApplyOptions::default());
    assert_eq!(report.applied(), 1);
    assert_eq!(
        LoftyStore.read_pictures(&flac.file).unwrap(),
        [(PictureKind::FrontCover, new.clone())]
    );
    assert_eq!(new.dimensions(), Some((600, 600)));

    let plan = journal
        .undo_plan(report.batch.as_ref().unwrap(), &LoftyStore)
        .unwrap();
    apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions::default(),
    );
    assert_eq!(
        LoftyStore.read_pictures(&flac.file).unwrap(),
        [(PictureKind::Other, untyped)]
    );
}

/// Set a file's modification time this far in the past.
fn age(path: &Path, by: std::time::Duration) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - by)
        .unwrap();
}

/// Every saved picture older than prune's settling time.
fn settle(pictures_dir: &Path) {
    for name in entries(pictures_dir) {
        age(&pictures_dir.join(name), std::time::Duration::from_hours(2));
    }
}

/// Rewrite a batch's header as if it had been applied `by` ago.
fn backdate_batch(journal_dir: &Path, id: &BatchId, by: std::time::Duration) {
    let file = journal_dir.join(format!("{id}.jsonl"));
    let text = fs::read_to_string(&file).unwrap();
    let then = std::time::SystemTime::now() - by;
    let secs = then
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let (head, rest) = text.split_once('\n').unwrap();
    let mut header: serde_json::Value = serde_json::from_str(head).unwrap();
    header["created"] = secs.into();
    fs::write(&file, format!("{header}\n{rest}")).unwrap();
}

/// Pruning deletes old batches and the saved pictures only they referred to; newer
/// batches can still be undone, pictures just saved are kept, and damaged batch files go
/// only once their name says they're old.
#[test]
fn pruning_drops_old_batches_and_the_pictures_only_they_need() {
    use std::time::{Duration, SystemTime};

    let covers: Vec<Picture> = (1..=3)
        .map(|i| Picture::from_image("", png(100 * i, 100 * i, 500 * i as usize)).unwrap())
        .collect();
    let flac = Scratch::copy_of("silence.flac");
    tag(
        &flac.file,
        &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![covers[0].clone()]),
    );
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let replace_cover = |cover: &Picture| {
        let mut changes = Changeset::new();
        changes.set_pictures(
            &flac.file,
            PictureKind::FrontCover,
            vec![cover.clone()],
            Source::Manual,
        );
        let report = apply(
            &changes.preview(&LoftyStore),
            &LoftyStore,
            &journal,
            &ApplyOptions::default(),
        );
        assert_eq!(report.applied(), 1);
        report.batch.unwrap()
    };
    // Batch A saves cover 1; batch B saves cover 2.
    let a = replace_cover(&covers[1]);
    let b = replace_cover(&covers[2]);
    let pictures_dir = journal_dir.0.join("pictures");
    let mut saved = [covers[0].hash().to_string(), covers[1].hash().to_string()];
    saved.sort();
    assert_eq!(entries(&pictures_dir), saved);

    // Make A ten days old, and every saved picture settled.
    backdate_batch(&journal_dir.0, &a, Duration::from_hours(240));
    settle(&pictures_dir);

    // A picture saved moments ago, which no record names yet, is kept.
    let fresh = pictures_dir.join(covers[2].hash().to_string());
    fs::write(&fresh, covers[2].data()).unwrap();

    let summary = journal.prune(Duration::from_hours(24 * 5)).unwrap();
    assert_eq!(summary.batches, std::slice::from_ref(&a));
    assert_eq!(summary.pictures, 1, "cover 1, needed only by A");
    assert!(summary.unreadable.is_empty());
    let mut left = [covers[1].hash().to_string(), covers[2].hash().to_string()];
    left.sort();
    assert_eq!(entries(&pictures_dir), left);
    let batches = journal.batches().unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].id, b);

    // B can still be undone: cover 2 comes back.
    let plan = journal.undo_plan(&b, &LoftyStore).unwrap();
    assert!(plan.lost_pictures.is_empty(), "{:?}", plan.lost_pictures);
    let undo = apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        &journal,
        &ApplyOptions {
            undoes: Some(b.clone()),
            ..ApplyOptions::default()
        },
    );
    assert_eq!(undo.applied(), 1);
    assert_eq!(front_cover(&flac.file), std::slice::from_ref(&covers[1]));

    // A damaged recent batch is reported and kept, and keeps every picture with it.
    let damaged_recent = journal_dir.0.join(format!(
        "{:013}-0000.jsonl",
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
    ));
    fs::write(&damaged_recent, "not json\n").unwrap();
    let orphan = Picture::from_image("", png(50, 50, 100)).unwrap();
    let orphan_file = pictures_dir.join(orphan.hash().to_string());
    fs::write(&orphan_file, orphan.data()).unwrap();
    settle(&pictures_dir);
    let summary = journal.prune(Duration::from_hours(1)).unwrap();
    assert_eq!(summary.unreadable.len(), 1, "{summary:?}");
    assert!(summary.batches.is_empty());
    assert_eq!(summary.pictures, 0);
    assert!(damaged_recent.exists() && orphan_file.exists());

    // Once old by its name, it's deleted, and the pictures with it.
    let damaged_old = journal_dir.0.join("0000000001000-0000.jsonl");
    fs::rename(&damaged_recent, &damaged_old).unwrap();
    let summary = journal
        .prune_before(SystemTime::now() + Duration::from_hours(1))
        .unwrap();
    assert!(summary.unreadable.is_empty(), "{summary:?}");
    assert!(!damaged_old.exists());
    assert!(journal.batches().unwrap().is_empty());
    assert!(entries(&pictures_dir).is_empty());
}
