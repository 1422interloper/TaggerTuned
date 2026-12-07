//! The journal's picture store: copies of the pictures batches replaced or removed, so undo
//! can put them back.
//!
//! Journal records are JSON lines, too small a home for images, so a record names each
//! picture by [`PictureRef`] and the bytes live here, one file per distinct image, named by
//! its hash: `pictures/<hash>`. The same cover on every track of an album is stored once,
//! however many batches replace it. Files are written before the record that names them,
//! and atomically, so a record never points at a missing or half-written image.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::picture::{Picture, PictureHash, PictureRef};

/// The directory, under the journal's, holding saved pictures.
pub(super) const DIR: &str = "pictures";

#[derive(Debug)]
pub(super) struct PictureStore {
    dir: PathBuf,
    /// Hashes known to be stored, so a batch writing one cover to many files checks it once.
    stored: HashSet<PictureHash>,
}

impl PictureStore {
    pub(super) fn new(journal: &Path) -> Self {
        Self {
            dir: journal.join(DIR),
            stored: HashSet::new(),
        }
    }

    fn path(&self, hash: PictureHash) -> PathBuf {
        self.dir.join(hash.to_string())
    }

    /// Save a picture's bytes, flushed to disk, unless they're already saved.
    pub(super) fn put(&mut self, picture: &Picture) -> io::Result<()> {
        let hash = picture.hash();
        if self.stored.contains(&hash) {
            return Ok(());
        }
        let path = self.path(hash);
        match fs::read(&path) {
            Ok(existing) if existing == picture.data() => {
                // Mark it as freshly used, so a prune running alongside doesn't remove it
                // before this batch's record names it (see `prune`).
                OpenOptions::new()
                    .write(true)
                    .open(&path)?
                    .set_modified(SystemTime::now())?;
                self.stored.insert(hash);
                return Ok(());
            }
            // Different bytes with the same hash: replacing them would break the undo of
            // whichever batch saved them. Vanishingly unlikely with a 128-bit hash.
            Ok(existing) if PictureHash::of(&existing) == hash => {
                return Err(io::Error::other(format!(
                    "two different pictures share the hash {hash}"
                )));
            }
            // Damaged: replace it.
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let temp = self
            .dir
            .join(format!(".{hash}.{}.partial", std::process::id()));
        let written = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(picture.data())?;
            file.sync_all()?;
            fs::rename(&temp, &path)?;
            File::open(&self.dir)?.sync_all()
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written?;
        self.stored.insert(hash);
        Ok(())
    }

    /// A saved picture, if its bytes are here and intact.
    pub(super) fn get(&self, picture: &PictureRef) -> Option<Picture> {
        let data = fs::read(self.path(picture.hash)).ok()?;
        (PictureHash::of(&data) == picture.hash).then(|| {
            Picture::from_file(
                picture.mime.clone(),
                picture.description.clone(),
                data.into(),
            )
        })
    }
}

/// What [`prune`] removed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pruned {
    pub(super) files: usize,
    pub(super) bytes: u64,
}

/// Remove saved pictures no batch refers to (`keep` holds those still referred to), and
/// leftovers of interrupted saves. Only files last modified before `settled` go: a batch
/// being applied saves a picture just before writing the record that names it, so a newer
/// picture may be about to be referred to. Saving reuses a stored picture by touching it,
/// which keeps it newer than `settled` too.
pub(super) fn prune(
    journal: &Path,
    keep: &HashSet<PictureHash>,
    settled: SystemTime,
) -> io::Result<Pruned> {
    let dir = journal.join(DIR);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Pruned::default()),
        Err(e) => return Err(e),
    };
    let mut pruned = Pruned::default();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let referred = name.parse::<PictureHash>().is_ok_and(|h| keep.contains(&h));
        let ours = name.parse::<PictureHash>().is_ok() || name.ends_with(".partial");
        if referred || !ours {
            continue;
        }
        let meta = entry.metadata()?;
        if !meta.is_file() || meta.modified()? >= settled {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => {
                pruned.files += 1;
                pruned.bytes += meta.len();
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(pruned)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn saves_once_and_checks_what_it_reads() {
        let dir = std::env::temp_dir().join(format!("tagger-core-pictures-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = PictureStore::new(&dir);
        let cover = Picture::new("image/png", "", &b"\x89PNG\r\n\x1a\nfake"[..]).unwrap();
        store.put(&cover).unwrap();
        store.put(&cover).unwrap();
        let file = dir.join(DIR).join(cover.hash().to_string());
        assert_eq!(fs::read(&file).unwrap(), cover.data());
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir.join(DIR)).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::read_dir(dir.join(DIR)).unwrap().count(), 1);

        let fresh = PictureStore::new(&dir);
        assert_eq!(fresh.get(&cover.to_ref()), Some(cover.clone()));
        fs::write(&file, b"damaged").unwrap();
        assert_eq!(fresh.get(&cover.to_ref()), None);
        // A new batch replaces the damaged copy.
        PictureStore::new(&dir).put(&cover).unwrap();
        assert_eq!(fresh.get(&cover.to_ref()), Some(cover));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A stored picture a new batch reuses counts as fresh, so a prune running alongside
    /// keeps it until that batch's record names it.
    #[test]
    fn reuse_refreshes_and_prune_spares_fresh_pictures() {
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("tagger-core-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cover = Picture::new("image/png", "", &b"\x89PNG\r\n\x1a\ncover"[..]).unwrap();
        PictureStore::new(&dir).put(&cover).unwrap();
        let file = dir.join(DIR).join(cover.hash().to_string());
        let two_hours_ago = SystemTime::now() - Duration::from_hours(2);
        let set_mtime = |t| {
            OpenOptions::new()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(t)
                .unwrap();
        };
        set_mtime(two_hours_ago);
        fs::write(dir.join(DIR).join(".x.1.partial"), b"half").unwrap();
        fs::write(dir.join(DIR).join("unrelated"), b"not ours").unwrap();

        // Reused by a new batch: touched, so a prune an hour back spares it.
        PictureStore::new(&dir).put(&cover).unwrap();
        let settled = SystemTime::now() - Duration::from_hours(1);
        let none = HashSet::new();
        assert!(fs::metadata(&file).unwrap().modified().unwrap() > settled);
        let pruned = prune(&dir, &none, SystemTime::UNIX_EPOCH + Duration::from_secs(1)).unwrap();
        assert_eq!(pruned, Pruned::default());

        // Settled and unreferred: removed, with the partial file; others are left.
        set_mtime(two_hours_ago);
        OpenOptions::new()
            .write(true)
            .open(dir.join(DIR).join(".x.1.partial"))
            .unwrap()
            .set_modified(two_hours_ago)
            .unwrap();
        let kept = HashSet::from([cover.hash()]);
        assert_eq!(prune(&dir, &kept, settled).unwrap().files, 1, "the partial");
        assert!(file.exists());
        assert_eq!(
            prune(&dir, &none, settled).unwrap(),
            Pruned {
                files: 1,
                bytes: cover.data().len() as u64
            }
        );
        assert_eq!(fs::read_dir(dir.join(DIR)).unwrap().count(), 1, "unrelated");
        fs::remove_dir_all(&dir).unwrap();
    }
}
