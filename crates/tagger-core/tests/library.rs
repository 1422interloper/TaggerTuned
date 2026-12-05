//! Scanning a folder of real files.

mod common;

use std::ffi::OsString;
use std::fs;
use std::ops::ControlFlow;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{TempDir, fixture_path};
use tagger_core::library::{
    AlbumKey, CacheError, Library, RescanSummary, ScanError, cache_file_name,
};
use tagger_core::store::{AudioFormat, FileTags, LoftyStore, TagError, TagStore, WriteOutcome};
use tagger_core::{Field, Picture, PictureKind, TagEdits};

const RELEASE: &str = "f5093c06-23e3-404f-aeaa-40f72885ee3a";

/// Counts reads, to tell which files a rescan actually read.
#[derive(Default)]
struct Counting(AtomicUsize);

impl TagStore for Counting {
    fn read(&self, path: &Path) -> Result<FileTags, TagError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        LoftyStore.read(path)
    }
    fn write(&self, path: &Path, edits: &TagEdits) -> Result<WriteOutcome, TagError> {
        LoftyStore.write(path, edits)
    }
    fn read_pictures(&self, path: &Path) -> Result<Vec<(PictureKind, Picture)>, TagError> {
        LoftyStore.read_pictures(path)
    }
}

impl Counting {
    fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}

fn add(root: &Path, rel: &str, fixture: &str, edits: &TagEdits) -> PathBuf {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(fixture_path(fixture), &path).unwrap();
    if !edits.is_empty() {
        LoftyStore.write(&path, edits).unwrap();
    }
    path
}

fn album(artist: &str, album: &str) -> TagEdits {
    TagEdits::new()
        .set(Field::AlbumArtist, [artist])
        .set(Field::Album, [album])
}

/// A small library: two folders of one album, a release-ID album whose tracks disagree on
/// the title, and the clutter a real library has.
fn library() -> TempDir {
    let root = TempDir::new();
    let r = &root.0;
    add(
        r,
        "Artist/Album (CD1)/01.flac",
        "silence.flac",
        &album("Artist", "Album"),
    );
    add(
        r,
        "Artist/Album (CD2)/01.flac",
        "silence.flac",
        &album("Artist", "Album"),
    );
    let mb = |name: &str| album("Other", name).set(Field::MusicBrainzAlbumId, [RELEASE]);
    add(r, "Other/Release/01.flac", "silence.flac", &mb("Release"));
    add(
        r,
        "Other/Release/02.flac",
        "silence.flac",
        &mb("Release (Deluxe)"),
    );
    // A FLAC with the wrong extension, a damaged file and a WAV without tags.
    add(r, "Misc/misnamed.mp3", "silence.flac", &TagEdits::new());
    fs::write(r.join("Misc/broken.flac"), b"not audio").unwrap();
    add(r, "Misc/untagged.wav", "silence.wav", &TagEdits::new());
    // Skipped: non-audio, hidden, a symlink loop.
    fs::write(r.join("Artist/Album (CD1)/cover.jpg"), b"").unwrap();
    fs::write(r.join("Artist/Album (CD1)/front.png"), b"").unwrap();
    fs::write(r.join("Artist/Album (CD1)/album.cue"), b"").unwrap();
    add(r, ".hidden/01.flac", "silence.flac", &TagEdits::new());
    add(r, "Misc/._misnamed.mp3", "silence.flac", &TagEdits::new());
    std::os::unix::fs::symlink(r, r.join("Misc/loop")).unwrap();
    std::os::unix::fs::symlink(r.join("Misc/untagged.wav"), r.join("Misc/link.wav")).unwrap();
    root
}

fn rel<'a>(root: &Path, paths: impl Iterator<Item = &'a Path>) -> Vec<String> {
    paths
        .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn scans_audio_and_skips_the_rest() {
    let root = library();
    let lib = Library::scan(&root.0, &LoftyStore).unwrap();
    assert_eq!(
        rel(&root.0, lib.tracks().map(|t| t.path.as_path())),
        [
            "Artist/Album (CD1)/01.flac",
            "Artist/Album (CD2)/01.flac",
            "Misc/misnamed.mp3",
            "Misc/untagged.wav",
            "Other/Release/01.flac",
            "Other/Release/02.flac",
        ]
    );
    assert_eq!(
        rel(&root.0, lib.failures().map(|(p, _)| p)),
        ["Misc/broken.flac"]
    );
    assert!(lib.walk_errors().is_empty());
    let misnamed = lib.track(&root.0.join("Misc/misnamed.mp3")).unwrap();
    assert_eq!(
        misnamed.tags.format,
        AudioFormat::Flac,
        "detected from content"
    );
    assert_eq!(
        rel(
            &root.0,
            lib.cover_files(&root.0.join("Artist/Album (CD1)"))
                .iter()
                .map(PathBuf::as_path)
        ),
        [
            "Artist/Album (CD1)/cover.jpg",
            "Artist/Album (CD1)/front.png"
        ]
    );
}

#[test]
fn groups_albums_by_release_id_then_tags() {
    let root = library();
    let lib = Library::scan(&root.0, &LoftyStore).unwrap();
    let albums = lib.albums();
    let by_key = |key: &AlbumKey| albums.iter().find(|a| &a.key == key).unwrap();

    let release = by_key(&AlbumKey::MusicBrainz(RELEASE.parse().unwrap()));
    assert_eq!(
        release.tracks.len(),
        2,
        "one release despite differing titles"
    );

    let split = by_key(&AlbumKey::Tags {
        artist: "Artist".into(),
        album: "Album".into(),
        release_date: String::new(),
    });
    assert_eq!(split.tracks.len(), 2);
    assert_eq!(split.folders.len(), 2, "one album over two folders");

    let untagged = by_key(&AlbumKey::Tags {
        artist: String::new(),
        album: String::new(),
        release_date: String::new(),
    });
    assert_eq!(untagged.tracks.len(), 2, "the misnamed FLAC and the WAV");
    assert_eq!(albums.len(), 3);
}

#[test]
fn rescan_reads_only_what_changed() {
    let root = library();
    let store = Counting::default();
    let mut lib = Library::scan(&root.0, &store).unwrap();
    assert_eq!(store.take(), 7, "six tracks and the broken file");

    let summary = lib.rescan(&store).unwrap();
    assert_eq!(store.take(), 0, "nothing changed, nothing read");
    assert_eq!(summary.unchanged, 7);

    LoftyStore
        .write(
            &root.0.join("Misc/untagged.wav"),
            &TagEdits::new().set(Field::Title, ["Now tagged"]),
        )
        .unwrap();
    fs::remove_file(root.0.join("Other/Release/02.flac")).unwrap();
    add(&root.0, "New/01.flac", "silence.flac", &TagEdits::new());
    let summary = lib.rescan(&store).unwrap();
    assert_eq!(
        summary,
        RescanSummary {
            added: 1,
            changed: 1,
            removed: 1,
            unchanged: 5,
        }
    );
    assert_eq!(store.take(), 2);
    let wav = lib.track(&root.0.join("Misc/untagged.wav")).unwrap();
    assert_eq!(wav.tags.tags.first(Field::Title), Some("Now tagged"));
    assert_eq!(lib.failures().len(), 1, "the broken file is still listed");
}

#[test]
fn cancelling_leaves_the_library_as_it_was() {
    let root = library();
    let mut seen = 0;
    let scan = Library::scan_with_progress(&root.0, &LoftyStore, |p| {
        seen = p.done;
        assert_eq!(p.total, 7);
        ControlFlow::Break(())
    });
    assert!(matches!(scan, Err(ScanError::Cancelled)));
    assert_eq!(seen, 1);

    let mut lib = Library::scan(&root.0, &LoftyStore).unwrap();
    fs::remove_file(root.0.join("Other/Release/02.flac")).unwrap();
    add(&root.0, "New/01.flac", "silence.flac", &TagEdits::new());
    add(&root.0, "New/02.flac", "silence.flac", &TagEdits::new());
    let rescan = lib.rescan_with_progress(&LoftyStore, |_| ControlFlow::Break(()));
    assert!(matches!(rescan, Err(ScanError::Cancelled)));
    assert_eq!(lib.len(), 6);
    assert!(lib.track(&root.0.join("Other/Release/02.flac")).is_some());
    assert_eq!(lib.failures().len(), 1);
}

#[test]
fn refresh_rereads_written_files() {
    let root = library();
    let mut lib = Library::scan(&root.0, &LoftyStore).unwrap();
    let file = root.0.join("Misc/untagged.wav");
    LoftyStore
        .write(&file, &TagEdits::new().set(Field::Title, ["T"]))
        .unwrap();
    let gone = root.0.join("Other/Release/02.flac");
    fs::remove_file(&gone).unwrap();
    lib.refresh(
        &LoftyStore,
        [file.as_path(), gone.as_path(), Path::new("/elsewhere.flac")],
    );
    assert_eq!(
        lib.track(&file).unwrap().tags.tags.first(Field::Title),
        Some("T")
    );
    assert!(lib.track(&gone).is_none());
    assert_eq!(lib.len(), 5);
}

#[test]
fn the_root_must_be_a_folder() {
    let root = library();
    let file = root.0.join("Misc/untagged.wav");
    assert!(matches!(
        Library::scan(&file, &LoftyStore),
        Err(ScanError::Root { .. })
    ));
    assert!(matches!(
        Library::scan(root.0.join("missing"), &LoftyStore),
        Err(ScanError::Root { .. })
    ));
}

#[test]
fn a_saved_library_loads_and_rescans_without_rereading() {
    let root = library();
    // Linux file names are bytes; this one isn't UTF-8.
    let latin1 = root
        .0
        .join(OsString::from_vec(b"Misc/caf\xe9.flac".to_vec()));
    fs::copy(fixture_path("silence.flac"), &latin1).unwrap();
    let store = Counting::default();
    let lib = Library::scan(&root.0, &store).unwrap();
    store.take();

    let cache_dir = TempDir::new();
    let cache = cache_dir.0.join("sub").join(cache_file_name(&root.0));
    lib.save(&cache).unwrap();
    assert_eq!(
        fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(cache.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let mut loaded = Library::load(&cache, &root.0).unwrap();
    assert_eq!(store.take(), 0);
    assert!(
        loaded.tracks().eq(lib.tracks()),
        "same tracks, stamps and tags"
    );
    assert!(loaded.track(&latin1).is_some());

    let summary = loaded.rescan(&store).unwrap();
    assert_eq!(
        store.take(),
        1,
        "only the broken file, as failures aren't cached"
    );
    assert_eq!((summary.unchanged, summary.added), (7, 1));
    assert_eq!(
        loaded.cover_files(&root.0.join("Artist/Album (CD1)")).len(),
        2
    );
}

#[test]
fn a_cache_that_does_not_apply_is_refused() {
    let root = library();
    let lib = Library::scan(&root.0, &LoftyStore).unwrap();
    let cache_dir = TempDir::new();
    let cache = cache_dir.0.join("library.jsonl");

    assert!(matches!(
        Library::load(&cache, &root.0),
        Err(CacheError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound
    ));
    lib.save(&cache).unwrap();
    assert!(matches!(
        Library::load(&cache, root.0.join("Artist")),
        Err(CacheError::Stale(_))
    ));

    let text = fs::read_to_string(&cache).unwrap();
    let edit = |from: &str, to: &str| {
        assert!(text.contains(from));
        fs::write(&cache, text.replacen(from, to, 1)).unwrap();
        Library::load(&cache, &root.0)
    };
    assert!(matches!(
        edit(r#""core":""#, r#""core":"0.0.0-old"#),
        Err(CacheError::Stale(_))
    ));
    let first_track = root.0.join("Artist/Album (CD1)/01.flac");
    assert!(matches!(
        edit(first_track.to_str().unwrap(), "/etc/passwd"),
        Err(CacheError::Corrupt { line: 2, .. })
    ));
    fs::write(&cache, &text[..text.len() - 20]).unwrap();
    assert!(matches!(
        Library::load(&cache, &root.0),
        Err(CacheError::Corrupt { .. })
    ));
}
