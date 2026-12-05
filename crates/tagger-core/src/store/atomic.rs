//! Crash-safe replacement of a file: write a copy, then rename it into place.
//!
//! A tag write can't be made atomic in place. lofty, for one, shifts a FLAC file's audio
//! when its tags change size, so a crash part-way through would leave a damaged file.
//! Instead the file is copied to a hidden temporary file in the same directory, the copy
//! is edited and flushed to disk, and it is renamed over the original. A rename within one
//! filesystem is atomic, so after a crash the path holds either the old file or the new
//! one, never a mix.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use super::{TagError, Unsupported, WriteOutcome};

/// Replace `path` with a copy that `write` has edited.
///
/// The copy keeps the original's permission bits and, when `preserve_mtime` is set, its
/// modification time. Symbolic links are refused rather than replaced by a regular file.
/// A hard-linked file gets a new inode, so its other links keep the old content.
pub(crate) fn replace(
    path: &Path,
    preserve_mtime: bool,
    write: impl FnOnce(&Path) -> Result<WriteOutcome, TagError>,
) -> Result<WriteOutcome, TagError> {
    let meta = fs::symlink_metadata(path).map_err(|e| TagError::io(path, e))?;
    if meta.file_type().is_symlink() {
        return Err(TagError::Unsupported {
            path: path.to_owned(),
            reason: Unsupported::Symlink,
        });
    }
    if !meta.is_file() {
        return Err(TagError::io(
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
        ));
    }
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };

    let temp = TempCopy::new(path, dir, &meta)?;
    let outcome = write(&temp.path)?;

    let io_err = |e| TagError::io(path, e);
    let file = OpenOptions::new()
        .write(true)
        .open(&temp.path)
        .map_err(io_err)?;
    if preserve_mtime {
        file.set_modified(meta.modified().map_err(io_err)?)
            .map_err(io_err)?;
    }
    file.sync_all().map_err(io_err)?;
    drop(file);

    fs::rename(&temp.path, path).map_err(io_err)?;
    temp.persisted();
    // Make the rename itself durable. Best effort: the new file is already in place, and
    // some filesystems (certain FUSE mounts) reject fsync on a directory.
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(outcome)
}

/// A temporary copy of a file, deleted on drop unless it was renamed into place.
struct TempCopy {
    path: PathBuf,
    keep: bool,
}

impl TempCopy {
    fn new(original: &Path, dir: &Path, meta: &fs::Metadata) -> Result<Self, TagError> {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        loop {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            // Short and independent of the original name, so it can't exceed NAME_MAX. The
            // extension keeps library scanners from treating it as audio.
            let mut name = OsString::from(".taggertuned-");
            name.push(format!("{}-{n}.tmp", std::process::id()));
            let path = dir.join(name);
            let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(TagError::io(original, e)),
            };
            let temp = Self { path, keep: false };
            let copy = File::open(original).and_then(|mut source| io::copy(&mut source, &mut file));
            copy.map_err(|e| TagError::io(original, e))?;
            fs::set_permissions(&temp.path, meta.permissions())
                .map_err(|e| TagError::io(original, e))?;
            return Ok(temp);
        }
    }

    fn persisted(mut self) {
        self.keep = true;
    }
}

impl Drop for TempCopy {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tagger-core-atomic-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn replaces_the_file_and_leaves_no_temporary() {
        let dir = scratch("ok");
        let file = dir.join("a.bin");
        fs::write(&file, b"old").unwrap();
        replace(&file, false, |temp| {
            assert_eq!(fs::read(temp).unwrap(), b"old", "edits a copy");
            fs::write(temp, b"new").unwrap();
            Ok(WriteOutcome::default())
        })
        .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"new");
        assert_eq!(entries(&dir), ["a.bin"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_write_leaves_the_original_and_no_temporary() {
        let dir = scratch("fail");
        let file = dir.join("a.bin");
        fs::write(&file, b"old").unwrap();
        let result = replace(&file, false, |temp| {
            fs::write(temp, b"half").unwrap();
            Err(TagError::Corrupt {
                path: temp.to_owned(),
                message: "boom".into(),
            })
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert_eq!(entries(&dir), ["a.bin"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn keeps_mode_and_optionally_mtime() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, SystemTime};

        let dir = scratch("meta");
        let file = dir.join("a.bin");
        fs::write(&file, b"old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();

        replace(&file, true, |temp| {
            fs::write(temp, b"new").unwrap();
            Ok(WriteOutcome::default())
        })
        .unwrap();
        let meta = fs::metadata(&file).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
        assert_eq!(meta.modified().unwrap(), old);

        replace(&file, false, |_| Ok(WriteOutcome::default())).unwrap();
        assert_ne!(fs::metadata(&file).unwrap().modified().unwrap(), old);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_symlinks() {
        let dir = scratch("link");
        let target = dir.join("real.bin");
        let link = dir.join("link.bin");
        fs::write(&target, b"old").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let result = replace(&link, false, |_| unreachable!("must not write"));
        assert!(matches!(
            result,
            Err(TagError::Unsupported {
                reason: Unsupported::Symlink,
                ..
            })
        ));
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
