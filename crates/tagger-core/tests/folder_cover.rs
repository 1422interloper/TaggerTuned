//! Folder images through changesets: which file is written, conversion to suit it,
//! conflicts, the journal and undo.

mod common;

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use common::{Scratch, TempDir, entries};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage};
use tagger_core::changeset::{
    ApplyOptions, ApplyReport, Changeset, FileOutcome, FolderPreview, Journal, Source, apply,
};
use tagger_core::store::{LoftyStore, TagStore};
use tagger_core::{Picture, PictureKind, TagEdits, sniff_mime};

/// A real, decodable image of one colour.
fn image(width: u32, height: u32, shade: u8, format: ImageFormat) -> Vec<u8> {
    let pixels = RgbImage::from_pixel(width, height, Rgb([shade, 255 - shade, 90]));
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(pixels)
        .write_to(&mut out, format)
        .unwrap();
    out.into_inner()
}

fn picture(width: u32, shade: u8, format: ImageFormat) -> Picture {
    Picture::from_image("", image(width, width, shade, format)).unwrap()
}

fn cover_for(folder: &Path, picture: &Picture) -> Changeset {
    let mut changes = Changeset::new();
    changes.set_folder_cover(folder, picture.clone(), Source::MusicBrainz);
    changes
}

fn apply_all(changes: &Changeset, journal: &Journal) -> ApplyReport {
    let report = apply(
        &changes.preview(&LoftyStore),
        &LoftyStore,
        journal,
        &ApplyOptions::default(),
    );
    assert!(report.stopped.is_none(), "{:?}", report.stopped);
    report
}

fn undo(report: &ApplyReport, journal: &Journal) -> ApplyReport {
    let batch = report.batch.clone().unwrap();
    let plan = journal.undo_plan(&batch, &LoftyStore).unwrap();
    assert!(plan.folder_conflicts.is_empty() && plan.lost_folder_images.is_empty());
    apply(
        &plan.changes.preview(&LoftyStore),
        &LoftyStore,
        journal,
        &ApplyOptions {
            undoes: Some(batch),
            ..ApplyOptions::default()
        },
    )
}

/// With no folder image, a `cover.jpg` is created, as JPEG whatever the picture was; undo
/// deletes it.
#[test]
fn creates_cover_jpg_and_undo_removes_it() {
    let album = TempDir::new();
    fs::write(album.0.join("01.flac"), b"not read").unwrap();
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let png = picture(64, 10, ImageFormat::Png);

    let changes = cover_for(&album.0, &png);
    let preview = changes.preview(&LoftyStore);
    let diff = preview.folder_diffs().next().expect("a folder change");
    assert_eq!(diff.file, album.0.join("cover.jpg"));
    assert_eq!(diff.before, None);
    let after = diff.after.as_ref().unwrap();
    assert_eq!(after.mime(), "image/jpeg");
    assert_eq!(preview.change_count(), 1);
    let text = preview.to_string();
    assert!(
        text.contains("cover.jpg\n  folder image: (none) → image/jpeg"),
        "{text}"
    );

    let report = apply_all(&changes, &journal);
    assert_eq!(report.applied(), 1);
    let written = fs::read(album.0.join("cover.jpg")).unwrap();
    assert_eq!(sniff_mime(&written), Some("image/jpeg"));
    assert_eq!(
        entries(&album.0),
        ["01.flac", "cover.jpg"],
        "no temporary left"
    );
    assert_eq!(journal.batches().unwrap()[0].files, 1);

    // Proposing it again changes nothing.
    let again = cover_for(&album.0, &png).preview(&LoftyStore);
    assert!(again.is_empty());
    assert!(matches!(again.folders(), [FolderPreview::Unchanged(_)]));

    assert_eq!(undo(&report, &journal).applied(), 1);
    assert_eq!(entries(&album.0), ["01.flac"]);
}

/// The image players show first is overwritten under its own name and with its own
/// permissions; lower-priority images are left alone; undo restores the exact bytes.
#[test]
fn overwrites_the_image_players_show_and_undo_restores_it() {
    let album = TempDir::new();
    let old_folder = image(40, 40, 200, ImageFormat::Jpeg);
    let old_front = image(30, 30, 100, ImageFormat::Png);
    fs::write(album.0.join("Folder.JPG"), &old_folder).unwrap();
    fs::write(album.0.join("front.png"), &old_front).unwrap();
    fs::set_permissions(
        album.0.join("Folder.JPG"),
        fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let jpeg = picture(80, 50, ImageFormat::Jpeg);

    let report = apply_all(&cover_for(&album.0, &jpeg), &journal);
    assert_eq!(report.applied(), 1);
    assert_eq!(report.files[0].0, album.0.join("Folder.JPG"));
    assert_eq!(entries(&album.0), ["Folder.JPG", "front.png"]);
    assert_eq!(
        fs::read(album.0.join("Folder.JPG")).unwrap(),
        jpeg.data(),
        "JPEG kept as is"
    );
    let mode = fs::metadata(album.0.join("Folder.JPG"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o640);
    assert_eq!(fs::read(album.0.join("front.png")).unwrap(), old_front);

    // Pruning keeps the saved copy while the batch that needs it is kept, however long
    // ago it was saved.
    let two_hours_ago = SystemTime::now() - Duration::from_hours(2);
    for name in entries(&journal_dir.0.join("pictures")) {
        fs::File::options()
            .write(true)
            .open(journal_dir.0.join("pictures").join(name))
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
    }
    let pruned = journal.prune(Duration::from_hours(1)).unwrap();
    assert_eq!((pruned.batches.len(), pruned.pictures), (0, 0));

    assert_eq!(undo(&report, &journal).applied(), 1);
    assert_eq!(fs::read(album.0.join("Folder.JPG")).unwrap(), old_folder);
}

/// A `cover.png` stays a PNG.
#[test]
fn keeps_the_existing_format() {
    let album = TempDir::new();
    fs::write(
        album.0.join("cover.png"),
        image(20, 20, 0, ImageFormat::Png),
    )
    .unwrap();
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let jpeg = picture(32, 70, ImageFormat::Jpeg);
    apply_all(&cover_for(&album.0, &jpeg), &journal);
    let written = fs::read(album.0.join("cover.png")).unwrap();
    assert_eq!(sniff_mime(&written), Some("image/png"));
    assert_eq!(entries(&album.0), ["cover.png"]);
}

/// A folder image changed after the preview isn't overwritten, and one changed after the
/// batch isn't undone.
#[test]
fn conflicts_before_apply_and_before_undo() {
    let album = TempDir::new();
    fs::write(
        album.0.join("cover.jpg"),
        image(20, 20, 0, ImageFormat::Jpeg),
    )
    .unwrap();
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let new = picture(32, 70, ImageFormat::Jpeg);

    let preview = cover_for(&album.0, &new).preview(&LoftyStore);
    let meddled = image(25, 25, 30, ImageFormat::Jpeg);
    fs::write(album.0.join("cover.jpg"), &meddled).unwrap();
    let report = apply(&preview, &LoftyStore, &journal, &ApplyOptions::default());
    assert!(matches!(
        &report.files[..],
        [(_, FileOutcome::Conflict { pictures, .. })] if pictures == &[PictureKind::FrontCover]
    ));
    assert_eq!(fs::read(album.0.join("cover.jpg")).unwrap(), meddled);

    let report = apply_all(&cover_for(&album.0, &new), &journal);
    fs::write(
        album.0.join("cover.jpg"),
        image(26, 26, 40, ImageFormat::Jpeg),
    )
    .unwrap();
    let plan = journal
        .undo_plan(report.batch.as_ref().unwrap(), &LoftyStore)
        .unwrap();
    assert_eq!(plan.folder_conflicts, [album.0.join("cover.jpg")]);
    assert!(plan.changes.is_empty());
}

/// Embedded covers and the folder image go in one batch, and come back together.
#[test]
fn track_and_folder_covers_in_one_batch() {
    let track = Scratch::copy_of("silence.flac");
    let old = picture(30, 1, ImageFormat::Jpeg);
    LoftyStore
        .write(
            &track.file,
            &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![old.clone()]),
        )
        .unwrap();
    let journal_dir = TempDir::new();
    let journal = Journal::open(&journal_dir.0).unwrap();
    let new = picture(48, 2, ImageFormat::Jpeg);

    let mut changes = cover_for(&track.dir, &new);
    changes.set_pictures(
        &track.file,
        PictureKind::FrontCover,
        vec![new.clone()],
        Source::MusicBrainz,
    );
    let report = apply_all(&changes, &journal);
    assert_eq!(report.applied(), 2);
    assert_eq!(journal.batches().unwrap().len(), 1);
    assert_eq!(fs::read(track.dir.join("cover.jpg")).unwrap(), new.data());

    assert_eq!(undo(&report, &journal).applied(), 2);
    assert!(!track.dir.join("cover.jpg").exists());
    let restored = LoftyStore.read_pictures(&track.file).unwrap();
    assert_eq!(restored, [(PictureKind::FrontCover, old)]);
}

/// Damaged art is refused at preview, before anything is written.
#[test]
fn damaged_pictures_fail_the_preview() {
    let album = TempDir::new();
    let png = image(20, 20, 0, ImageFormat::Png);
    let broken = Picture::new("image/png", "", &png[..png.len() / 2]).unwrap();
    let preview = cover_for(&album.0, &broken).preview(&LoftyStore);
    assert!(preview.is_empty());
    assert!(matches!(preview.folders(), [FolderPreview::Failed { .. }]));
    assert!(preview.to_string().contains("can't be changed"));
    assert!(entries(&album.0).is_empty());
}
