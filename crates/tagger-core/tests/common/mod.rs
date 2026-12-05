//! Helpers shared by the integration tests.

#![allow(dead_code)] // Each test crate uses a different subset.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A copy of a fixture in its own temporary directory, removed on drop.
pub(crate) struct Scratch {
    pub(crate) dir: PathBuf,
    pub(crate) file: PathBuf,
}

impl Scratch {
    pub(crate) fn empty_dir() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tagger-core-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn copy_of(fixture: &str) -> Self {
        let dir = Self::empty_dir();
        let file = dir.join(fixture);
        fs::copy(fixture_path(fixture), &file).unwrap();
        Self { dir, file }
    }

    pub(crate) fn with_bytes(name: &str, bytes: &[u8]) -> Self {
        let dir = Self::empty_dir();
        let file = dir.join(name);
        fs::write(&file, bytes).unwrap();
        Self { dir, file }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// An empty temporary directory, removed on drop.
pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        Self(Scratch::empty_dir())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The names in a directory, sorted.
pub(crate) fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
