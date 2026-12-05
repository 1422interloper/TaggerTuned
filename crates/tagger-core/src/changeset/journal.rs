//! The undo journal: a record of every applied batch, written before the files are.
//!
//! Each batch is one JSON-lines file in the journal directory, named after its
//! [`BatchId`]. For every file it records, flushed to disk before the file is touched,
//! the file's full tag set and the changes about to be made; once the file is written it
//! records the tag set read back. Undo compares the two and restores only what changed.
//!
//! Undo restores tag values, not the file's exact bytes: keeping a full copy of every file
//! would double the size of a lossless library.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::preview::FieldDiff;
use super::{Changeset, Source};
use crate::field::Field;
use crate::store::{TagError, TagStore};
use crate::tags::TagSet;

const VERSION: u32 = 1;
const EXTENSION: &str = "jsonl";

/// The undo journal, kept in a directory the caller chooses (the apps use
/// `$XDG_DATA_HOME/taggertuned/journal`).
#[derive(Debug, Clone)]
pub struct Journal {
    dir: PathBuf,
}

/// Identifies a batch: digits and hyphens only, so an ID from user input can't name a
/// file outside the journal. IDs sort in the order batches were created.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BatchId(String);

/// A string that isn't a valid [`BatchId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidBatchId(pub String);

/// A past batch, as listed by [`Journal::batches`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSummary {
    /// The batch.
    pub id: BatchId,
    /// When it was applied.
    pub created: SystemTime,
    /// The caller's description, e.g. "Assistant: fix album X".
    pub label: Option<String>,
    /// Files written.
    pub files: usize,
    /// Files whose write may have been interrupted (no record of the result).
    pub interrupted: usize,
    /// The batch this one undid, if it was an undo.
    pub undoes: Option<BatchId>,
    /// The later batch that undid this one.
    pub undone_by: Option<BatchId>,
}

/// What undoing a batch would take: a changeset to preview and apply as usual.
#[derive(Debug)]
pub struct UndoPlan {
    /// The batch being undone.
    pub batch: BatchId,
    /// Changes restoring the old values ([`Source::Undo`]).
    pub changes: Changeset,
    /// Fields changed again since the batch. They're left alone rather than overwritten.
    pub conflicts: Vec<(PathBuf, Vec<Field>)>,
    /// Files that couldn't be read.
    pub unreadable: Vec<(PathBuf, TagError)>,
    /// Set if the batch was already undone.
    pub already_undone_by: Option<BatchId>,
}

/// The journal couldn't be read or written.
#[derive(Debug)]
#[non_exhaustive]
pub enum JournalError {
    /// A journal file or the directory couldn't be accessed.
    Io {
        /// The journal file or directory.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A journal file is damaged or from a newer version.
    Corrupt {
        /// The journal file.
        path: PathBuf,
        /// The line, from 1.
        line: usize,
        /// What's wrong.
        message: String,
    },
    /// No batch has this ID.
    UnknownBatch(BatchId),
}

/// One line of a batch file.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Record {
    Batch {
        version: u32,
        id: String,
        /// Seconds since the Unix epoch.
        created: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undoes: Option<String>,
    },
    /// Written before a file is touched.
    Before {
        #[serde(flatten)]
        path: EncodedPath,
        tags: BTreeMap<String, Vec<String>>,
        changes: BTreeMap<String, Vec<String>>,
    },
    /// Written once the file has been replaced: its tags read back.
    After {
        #[serde(flatten)]
        path: EncodedPath,
        tags: BTreeMap<String, Vec<String>>,
    },
    /// Appended when a later batch undoes this one.
    Undone { by: String },
}

/// A path as JSON: a string when it's valid UTF-8, otherwise its bytes in hex (Linux file
/// names are arbitrary bytes).
#[derive(Debug, Serialize, Deserialize)]
struct EncodedPath {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path_hex: Option<String>,
}

impl EncodedPath {
    fn new(path: &Path) -> Self {
        match path.to_str() {
            Some(s) => Self {
                path: Some(s.to_owned()),
                path_hex: None,
            },
            None => Self {
                path: None,
                path_hex: Some(path.as_os_str().as_bytes().iter().fold(
                    String::new(),
                    |mut hex, b| {
                        use std::fmt::Write as _;
                        let _ = write!(hex, "{b:02x}");
                        hex
                    },
                )),
            },
        }
    }

    fn decode(self) -> Result<PathBuf, String> {
        if let Some(path) = self.path {
            return Ok(PathBuf::from(path));
        }
        let hex = self.path_hex.ok_or("record has no path")?;
        if hex.len() % 2 != 0 {
            return Err("odd-length path_hex".into());
        }
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .map_err(|e| format!("bad path_hex: {e}"))?;
        Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
}

fn encode_tags(tags: &TagSet) -> BTreeMap<String, Vec<String>> {
    tags.iter()
        .map(|(field, values)| (field.name().to_owned(), values.to_vec()))
        .collect()
}

fn decode_tags(tags: BTreeMap<String, Vec<String>>) -> Result<TagSet, String> {
    let mut set = TagSet::new();
    for (name, values) in tags {
        set.set(parse_field(&name)?, values);
    }
    Ok(set)
}

/// A field by canonical name, or by alias so journals survive a field being renamed.
fn parse_field(name: &str) -> Result<Field, String> {
    Field::from_str(name)
        .ok()
        .or_else(|| Field::from_key(name))
        .ok_or_else(|| format!("unknown field {name:?}"))
}

impl BatchId {
    /// The ID as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn generate() -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self(format!("{millis:013}-{n:04}"))
    }
}

impl FromStr for BatchId {
    type Err = InvalidBatchId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let valid =
            !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Self(s.to_owned()))
        } else {
            Err(InvalidBatchId(s.to_owned()))
        }
    }
}

impl fmt::Display for BatchId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for InvalidBatchId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a batch ID: {:?}", self.0)
    }
}

impl std::error::Error for InvalidBatchId {}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "undo journal {}: {source}", path.display()),
            Self::Corrupt {
                path,
                line,
                message,
            } => write!(f, "undo journal {}:{line}: {message}", path.display()),
            Self::UnknownBatch(id) => write!(f, "no batch {id} in the undo journal"),
        }
    }
}

impl std::error::Error for JournalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> JournalError {
    let path = path.to_owned();
    move |source| JournalError::Io { path, source }
}

/// A batch file being written.
pub(super) struct BatchWriter {
    id: BatchId,
    path: PathBuf,
    file: File,
}

impl BatchWriter {
    pub(super) fn id(&self) -> &BatchId {
        &self.id
    }

    fn append(&mut self, record: &Record) -> Result<(), JournalError> {
        let mut line = serde_json::to_vec(record).expect("journal records always serialise");
        line.push(b'\n');
        self.file
            .write_all(&line)
            .and_then(|()| self.file.sync_data())
            .map_err(io_err(&self.path))
    }

    /// Record a file's state before it's written, and what's about to change.
    pub(super) fn before(
        &mut self,
        path: &Path,
        tags: &TagSet,
        changes: &[FieldDiff],
    ) -> Result<(), JournalError> {
        self.append(&Record::Before {
            path: EncodedPath::new(path),
            tags: encode_tags(tags),
            changes: changes
                .iter()
                .map(|d| (d.field.name().to_owned(), d.after.clone()))
                .collect(),
        })
    }

    /// Record a file's tags as read back after the write.
    pub(super) fn after(&mut self, path: &Path, tags: &TagSet) -> Result<(), JournalError> {
        self.append(&Record::After {
            path: EncodedPath::new(path),
            tags: encode_tags(tags),
        })
    }
}

/// A batch file, parsed.
struct Batch {
    summary: BatchSummary,
    /// Per file, in the order written: tags before, intended changes, tags after (if the
    /// write completed).
    files: Vec<(PathBuf, TagSet, TagSet)>,
}

impl Journal {
    /// Use `dir` as the journal, creating it (readable by the owner only) if needed.
    ///
    /// # Errors
    /// [`JournalError::Io`] if the directory can't be created.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, JournalError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(io_err(&dir))?;
        // Batches name files and hold their tags: keep them private.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(io_err(&dir))?;
        Ok(Self { dir })
    }

    /// The journal directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn batch_path(&self, id: &BatchId) -> PathBuf {
        self.dir.join(format!("{id}.{EXTENSION}"))
    }

    pub(super) fn begin(
        &self,
        label: Option<&str>,
        undoes: Option<&BatchId>,
    ) -> Result<BatchWriter, JournalError> {
        loop {
            let id = BatchId::generate();
            let path = self.batch_path(&id);
            let file = match OpenOptions::new().append(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err(&path)(e)),
            };
            let mut writer = BatchWriter { id, path, file };
            let created = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            writer.append(&Record::Batch {
                version: VERSION,
                id: writer.id.0.clone(),
                created,
                label: label.map(str::to_owned),
                undoes: undoes.map(|id| id.0.clone()),
            })?;
            return Ok(writer);
        }
    }

    pub(super) fn mark_undone(&self, batch: &BatchId, by: &BatchId) -> Result<(), JournalError> {
        let path = self.batch_path(batch);
        let mut file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(io_err(&path))?;
        let mut line = serde_json::to_vec(&Record::Undone { by: by.0.clone() })
            .expect("journal records always serialise");
        line.push(b'\n');
        file.write_all(&line)
            .and_then(|()| file.sync_data())
            .map_err(io_err(&path))
    }

    /// Every batch, newest first.
    ///
    /// # Errors
    /// [`JournalError::Io`] or [`JournalError::Corrupt`] if a batch file can't be read.
    pub fn batches(&self) -> Result<Vec<BatchSummary>, JournalError> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(io_err(&self.dir))? {
            let entry = entry.map_err(io_err(&self.dir))?;
            let name = entry.file_name();
            let Some(stem) = name
                .to_str()
                .and_then(|n| n.strip_suffix(&format!(".{EXTENSION}")))
            else {
                continue;
            };
            if let Ok(id) = stem.parse::<BatchId>() {
                ids.push(id);
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        ids.iter()
            .map(|id| self.load(id).map(|batch| batch.summary))
            .collect()
    }

    /// A changeset that would restore the values a batch replaced. Only fields that still
    /// hold the batch's values are restored; any changed since are reported as conflicts.
    /// Apply the plan's changes with [`super::ApplyOptions::undoes`] set to record the undo.
    ///
    /// # Errors
    /// [`JournalError::UnknownBatch`], or a journal file that can't be read.
    pub fn undo_plan(&self, id: &BatchId, store: &impl TagStore) -> Result<UndoPlan, JournalError> {
        let batch = self.load(id)?;
        let mut plan = UndoPlan {
            batch: id.clone(),
            changes: Changeset::new(),
            conflicts: Vec::new(),
            unreadable: Vec::new(),
            already_undone_by: batch.summary.undone_by,
        };
        for (path, before, after) in batch.files {
            let current = match store.read(&path) {
                Ok(current) => current.tags,
                Err(error) => {
                    plan.unreadable.push((path, error));
                    continue;
                }
            };
            let fields: BTreeSet<Field> = before
                .iter()
                .chain(after.iter())
                .map(|(field, _)| field)
                .collect();
            let mut conflicts = Vec::new();
            for field in fields {
                let (old, new) = (before.get(field), after.get(field));
                if old == new {
                    continue;
                }
                if current.get(field) == new {
                    plan.changes
                        .set(path.clone(), field, old.to_vec(), Source::Undo);
                } else if current.get(field) != old {
                    conflicts.push(field);
                }
            }
            if !conflicts.is_empty() {
                plan.conflicts.push((path, conflicts));
            }
        }
        Ok(plan)
    }

    fn load(&self, id: &BatchId) -> Result<Batch, JournalError> {
        let path = self.batch_path(id);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(JournalError::UnknownBatch(id.clone()));
            }
            Err(e) => return Err(io_err(&path)(e)),
        };
        let mut lines: Vec<String> = BufReader::new(file)
            .lines()
            .collect::<Result<_, _>>()
            .map_err(io_err(&path))?;
        let corrupt = |line: usize, message: String| JournalError::Corrupt {
            path: path.clone(),
            line,
            message,
        };

        let mut records = Vec::with_capacity(lines.len());
        let last = lines.len();
        for (i, line) in lines.drain(..).enumerate() {
            match serde_json::from_str::<Record>(&line) {
                Ok(record) => records.push(record),
                // A crash can leave the final line half-written; everything before it stands.
                Err(_) if i + 1 == last && i > 0 => break,
                Err(e) => return Err(corrupt(i + 1, e.to_string())),
            }
        }

        let mut records = records.into_iter().enumerate();
        let Some((
            _,
            Record::Batch {
                version,
                created,
                label,
                undoes,
                ..
            },
        )) = records.next()
        else {
            return Err(corrupt(1, "missing batch header".into()));
        };
        if version != VERSION {
            return Err(corrupt(1, format!("unsupported journal version {version}")));
        }
        let parse_id = |line: usize, s: String| {
            s.parse::<BatchId>()
                .map_err(|e| corrupt(line, e.to_string()))
        };
        let mut summary = BatchSummary {
            id: id.clone(),
            created: UNIX_EPOCH + Duration::from_secs(created),
            label,
            files: 0,
            interrupted: 0,
            undoes: undoes.map(|u| parse_id(1, u)).transpose()?,
            undone_by: None,
        };

        // Per path: tags before, and tags after (recorded, or reconstructed from the
        // intended changes when the write's outcome wasn't recorded).
        let mut files: Vec<(PathBuf, TagSet, Option<TagSet>, TagSet)> = Vec::new();
        for (i, record) in records {
            let line = i + 1;
            match record {
                Record::Before {
                    path,
                    tags,
                    changes,
                } => {
                    let path = path.decode().map_err(|m| corrupt(line, m))?;
                    let before = decode_tags(tags).map_err(|m| corrupt(line, m))?;
                    let mut intended = before.clone();
                    for (name, values) in changes {
                        intended.set(parse_field(&name).map_err(|m| corrupt(line, m))?, values);
                    }
                    files.push((path, before, None, intended));
                }
                Record::After { path, tags } => {
                    let path = path.decode().map_err(|m| corrupt(line, m))?;
                    let after = decode_tags(tags).map_err(|m| corrupt(line, m))?;
                    let entry = files
                        .iter_mut()
                        .rev()
                        .find(|(p, _, done, _)| *p == path && done.is_none())
                        .ok_or_else(|| corrupt(line, "result without a prior record".into()))?;
                    entry.2 = Some(after);
                }
                Record::Undone { by } => summary.undone_by = Some(parse_id(line, by)?),
                Record::Batch { .. } => return Err(corrupt(line, "second batch header".into())),
            }
        }

        let files = files
            .into_iter()
            .map(|(path, before, after, intended)| {
                if after.is_some() {
                    summary.files += 1;
                } else {
                    summary.interrupted += 1;
                }
                (path, before, after.unwrap_or(intended))
            })
            .collect();
        Ok(Batch { summary, files })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_ids_cannot_escape_the_journal() {
        assert!("1733393112000-0001".parse::<BatchId>().is_ok());
        for bad in ["", "../x", "1/2", "a", "1 2", &"1".repeat(65)] {
            assert!(bad.parse::<BatchId>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn non_utf8_paths_survive() {
        let path = PathBuf::from(std::ffi::OsString::from_vec(
            b"/music/caf\xe9.flac".to_vec(),
        ));
        let encoded = EncodedPath::new(&path);
        assert_eq!(
            encoded.path_hex.as_deref(),
            Some("2f6d757369632f636166e92e666c6163")
        );
        assert_eq!(encoded.decode().unwrap(), path);
        assert_eq!(
            EncodedPath::new(Path::new("/a/b.flac")).decode().unwrap(),
            Path::new("/a/b.flac")
        );
    }
}
