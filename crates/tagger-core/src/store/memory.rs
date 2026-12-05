//! An in-memory [`TagStore`] for testing code that sits on top of tag I/O.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use super::{Container, FileTags, TagError, TagStore, WriteOutcome, custom_key, native_custom_key};
use crate::tags::TagEdits;

/// Holds [`FileTags`] by path. Writes validate and apply edits exactly as [`LoftyStore`]
/// does at the field level, without touching the filesystem.
///
/// [`LoftyStore`]: super::LoftyStore
#[derive(Debug, Default)]
pub struct MemoryStore {
    files: Mutex<HashMap<PathBuf, FileTags>>,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a file.
    pub fn insert(&self, path: impl Into<PathBuf>, tags: FileTags) {
        self.lock().insert(path.into(), tags);
    }

    /// A copy of a file's current tags.
    #[must_use]
    pub fn get(&self, path: &Path) -> Option<FileTags> {
        self.lock().get(path).cloned()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, FileTags>> {
        // The map is always left consistent, so a panic elsewhere can't poison its contents.
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn not_found(path: &Path) -> TagError {
    TagError::io(path, io::Error::from(io::ErrorKind::NotFound))
}

impl TagStore for MemoryStore {
    fn read(&self, path: &Path) -> Result<FileTags, TagError> {
        self.get(path).ok_or_else(|| not_found(path))
    }

    fn write(&self, path: &Path, edits: &TagEdits) -> Result<WriteOutcome, TagError> {
        let mut edits = edits.validated()?;
        let mut files = self.lock();
        let file = files.get_mut(path).ok_or_else(|| not_found(path))?;
        edits.widen_number_pairs(&file.tags);
        for (field, values) in edits.iter() {
            file.tags.set(field, values.iter().cloned());
        }
        if edits.custom().next().is_some() {
            let container = *file.source.get_or_insert(Container::VorbisComments);
            for (key, values) in edits.custom() {
                file.unmapped
                    .retain(|(native, _)| custom_key(container, native).as_ref() != Some(key));
                let native = native_custom_key(container, key);
                file.unmapped
                    .extend(values.iter().map(|v| (native.clone(), v.clone())));
            }
        }
        Ok(WriteOutcome::default())
    }

    /// Writes to memory are already all-or-nothing, so there's no temporary copy.
    fn write_atomic(
        &self,
        path: &Path,
        edits: &TagEdits,
        _preserve_mtime: bool,
    ) -> Result<WriteOutcome, TagError> {
        self.write(path, edits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::Field;
    use crate::store::AudioFormat;
    use crate::tags::TagSet;

    #[test]
    fn write_then_read() {
        let store = MemoryStore::new();
        let path = Path::new("/music/a.flac");
        store.insert(
            path,
            FileTags {
                format: AudioFormat::Flac,
                containers: vec![],
                source: None,
                tags: TagSet::new(),
                unmapped: vec![],
                partial: false,
            },
        );
        store
            .write(path, &TagEdits::new().set(Field::Album, ["Album"]))
            .unwrap();
        assert_eq!(
            store.read(path).unwrap().tags.first(Field::Album),
            Some("Album")
        );
        assert!(matches!(
            store.write(path, &TagEdits::new().set(Field::Track, ["x"])),
            Err(TagError::InvalidValue(_))
        ));
        assert!(matches!(
            store.read(Path::new("/nope")),
            Err(TagError::Io { .. })
        ));
    }
}
