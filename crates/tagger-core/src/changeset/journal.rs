//! The undo journal: a record of every applied batch, written before the files are.
//!
//! Each batch is one JSON-lines file in the journal directory, named after its
//! [`BatchId`]. For every file it records, flushed to disk before the file is touched,
//! the file's full tag set and the changes about to be made; once the file is written it
//! records the tag set read back. Undo compares the two and restores only what changed.
//!
//! Undo restores tag values, not the file's exact bytes: keeping a full copy of every file
//! would double the size of a lossless library.
//!
//! History is kept for [`Journal::DEFAULT_RETENTION`] (90 days): the apps call
//! [`Journal::prune`] at start, which deletes older batches and the saved pictures only
//! they referred to.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::folder;
use super::pictures::{self, PictureStore};
use super::preview::{FieldDiff, PictureDiff};
use super::rename::{Renames, same_file};
use super::{Changeset, Source};
use crate::encoding::{EncodedPath, parse_field};
use crate::picture::{Picture, PictureHash, PictureKind, PictureRef};
use crate::store::{FileTags, TagError, TagStore};
use crate::tags::{CustomKey, TagKey};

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
    /// Fields (and custom tags) changed again since the batch. They're left alone rather
    /// than overwritten.
    pub conflicts: Vec<(PathBuf, Vec<TagKey>)>,
    /// Picture kinds changed again since the batch, likewise left alone.
    pub picture_conflicts: Vec<(PathBuf, Vec<PictureKind>)>,
    /// Pictures that can't be restored because their saved copies are missing or damaged
    /// (see [`Journal`]'s picture store).
    pub lost_pictures: Vec<(PathBuf, PictureKind)>,
    /// Folder images changed again since the batch, likewise left alone.
    pub folder_conflicts: Vec<PathBuf>,
    /// Folder images whose old content can't be restored, its saved copy being missing or
    /// damaged.
    pub lost_folder_images: Vec<PathBuf>,
    /// Moves putting files back where the batch found them. Preview them and apply them with
    /// [`super::apply_renames`] (with [`super::ApplyOptions::undoes`] set), as the tag
    /// changes are applied with [`super::apply`].
    pub renames: Renames,
    /// Moved files that have since moved again or been replaced, as `(old path, new path)`:
    /// left alone.
    pub move_conflicts: Vec<(PathBuf, PathBuf)>,
    /// Moves interrupted between linking the new name and removing the old, leaving the
    /// file under both names: the old one, which undo leaves alone. Remove the new name by
    /// hand if it's not wanted.
    pub interrupted_moves: Vec<(PathBuf, PathBuf)>,
    /// Files that couldn't be read.
    pub unreadable: Vec<(PathBuf, TagError)>,
    /// Set if the batch was already undone.
    pub already_undone_by: Option<BatchId>,
}

/// What [`Journal::prune`] removed.
#[derive(Debug, Default)]
pub struct PruneSummary {
    /// The batches deleted, oldest first.
    pub batches: Vec<BatchId>,
    /// Saved pictures deleted, no longer referred to by any batch.
    pub pictures: usize,
    /// Disk space freed, in bytes.
    pub bytes: u64,
    /// Recent batch files that couldn't be read. They're kept, and while there are any no
    /// saved picture is deleted, since they may refer to any of them.
    pub unreadable: Vec<JournalError>,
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
    /// Written before a file is touched. Pictures are recorded only for the kinds being
    /// changed (an empty list: the file had none), and their bytes saved first.
    Before {
        #[serde(flatten)]
        path: EncodedPath,
        tags: BTreeMap<String, Vec<String>>,
        changes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pictures: PictureSnapshot,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        picture_changes: PictureSnapshot,
    },
    /// Written once the file has been replaced: its tags read back, and its pictures of
    /// the kinds changed.
    After {
        #[serde(flatten)]
        path: EncodedPath,
        tags: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        pictures: PictureSnapshot,
    },
    /// A folder image, written before it's replaced (or created, or removed): its old
    /// content, saved first, and its new content.
    Folder {
        #[serde(flatten)]
        path: EncodedPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<PictureRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<PictureRef>,
    },
    /// A file about to be moved. Written before the move.
    Moved { from: EncodedPath, to: EncodedPath },
    /// Appended when a later batch undoes this one.
    Undone { by: String },
}

impl BatchId {
    /// The ID as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// When the batch was created, from the ID's leading milliseconds.
    fn created(&self) -> Option<SystemTime> {
        let millis = self.0.split('-').next()?.parse::<u64>().ok()?;
        UNIX_EPOCH.checked_add(Duration::from_millis(millis))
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
    pictures: PictureStore,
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

    /// Record a file's state before it's written, and what's about to change. `pictures`
    /// are the file's current pictures of the kinds in `picture_changes`; their bytes are
    /// saved to the picture store first.
    pub(super) fn before(
        &mut self,
        path: &Path,
        tags: &FileTags,
        changes: &[FieldDiff],
        pictures: &[(PictureKind, Picture)],
        picture_changes: &[PictureDiff],
    ) -> Result<(), JournalError> {
        let mut before = PictureSnapshot::new();
        for d in picture_changes {
            before.insert(d.kind, Vec::new());
        }
        for (kind, picture) in pictures {
            if let Some(refs) = before.get_mut(kind) {
                let dir = self
                    .path
                    .parent()
                    .unwrap_or(Path::new(""))
                    .join(pictures::DIR);
                self.pictures.put(picture).map_err(io_err(&dir))?;
                refs.push(picture.to_ref());
            }
        }
        self.append(&Record::Before {
            path: EncodedPath::new(path),
            tags: encode_snapshot(&snapshot(tags)),
            changes: changes
                .iter()
                .map(|d| (encode_key(&d.key), d.after.clone()))
                .collect(),
            pictures: before,
            picture_changes: picture_changes
                .iter()
                .map(|d| (d.kind, d.after.iter().map(Picture::to_ref).collect()))
                .collect(),
        })
    }

    /// Record a folder image about to be written: its old content (saved to the picture
    /// store first) and its new content. The write is a single atomic rename, so there's
    /// no separate record of the result: undo compares the file with both.
    pub(super) fn folder(
        &mut self,
        file: &Path,
        before: Option<&Picture>,
        after: Option<&Picture>,
    ) -> Result<(), JournalError> {
        if let Some(picture) = before {
            let dir = self
                .path
                .parent()
                .unwrap_or(Path::new(""))
                .join(pictures::DIR);
            self.pictures.put(picture).map_err(io_err(&dir))?;
        }
        self.append(&Record::Folder {
            path: EncodedPath::new(file),
            before: before.map(Picture::to_ref),
            after: after.map(Picture::to_ref),
        })
    }

    /// Record a file about to be moved. The move is a link then an unlink, so there's no
    /// separate record of the result: undo looks at which names exist.
    pub(super) fn moved(&mut self, from: &Path, to: &Path) -> Result<(), JournalError> {
        self.append(&Record::Moved {
            from: EncodedPath::new(from),
            to: EncodedPath::new(to),
        })
    }

    /// Record a file's tags as read back after the write, and its pictures of the kinds
    /// that were changed.
    pub(super) fn after(
        &mut self,
        path: &Path,
        tags: &FileTags,
        pictures: PictureSnapshot,
    ) -> Result<(), JournalError> {
        self.append(&Record::After {
            path: EncodedPath::new(path),
            tags: encode_snapshot(&snapshot(tags)),
            pictures,
        })
    }
}

/// A file's values by field and custom tag, as the journal records them.
type Snapshot = BTreeMap<TagKey, Vec<String>>;

/// A file's pictures of some kinds, as the journal records them.
pub(super) type PictureSnapshot = BTreeMap<PictureKind, Vec<PictureRef>>;

fn snapshot(tags: &FileTags) -> Snapshot {
    tags.tags
        .iter()
        .map(|(field, values)| (TagKey::Field(field), values.to_vec()))
        .chain(
            tags.custom()
                .into_iter()
                .map(|(k, v)| (TagKey::Custom(k), v)),
        )
        .collect()
}

/// A field by name; a custom tag as `custom:NAME` (field names never hold a colon).
fn encode_key(key: &TagKey) -> String {
    match key {
        TagKey::Field(field) => field.name().to_owned(),
        TagKey::Custom(key) => format!("custom:{key}"),
    }
}

fn decode_key(name: &str) -> Result<TagKey, String> {
    match name.strip_prefix("custom:") {
        Some(custom) => Ok(TagKey::Custom(CustomKey::from_file(custom))),
        None => parse_field(name).map(TagKey::Field),
    }
}

fn encode_snapshot(snapshot: &Snapshot) -> BTreeMap<String, Vec<String>> {
    snapshot
        .iter()
        .map(|(k, v)| (encode_key(k), v.clone()))
        .collect()
}

fn decode_snapshot(map: BTreeMap<String, Vec<String>>) -> Result<Snapshot, String> {
    let mut snapshot = Snapshot::new();
    for (name, values) in map {
        set(&mut snapshot, decode_key(&name)?, values);
    }
    Ok(snapshot)
}

/// Set a key's values, removing it when there are none.
fn set(snapshot: &mut Snapshot, key: TagKey, values: Vec<String>) {
    if values.is_empty() {
        snapshot.remove(&key);
    } else {
        snapshot.insert(key, values);
    }
}

/// A batch file, parsed.
struct Batch {
    summary: BatchSummary,
    /// Per file, in the order written.
    files: Vec<FileRecord>,
    /// Folder images: the file, its content before, and after.
    folders: Vec<(PathBuf, Option<PictureRef>, Option<PictureRef>)>,
    /// Moves, in the order made: `(from, to)`.
    moves: Vec<(PathBuf, PathBuf)>,
}

/// One file's record in a batch: its state before, and after (as read back, or as
/// intended if the write's outcome wasn't recorded).
struct FileRecord {
    path: PathBuf,
    before: Snapshot,
    after: Snapshot,
    pictures_before: PictureSnapshot,
    pictures_after: PictureSnapshot,
}

/// A record being assembled while a batch file is read.
struct Pending {
    path: PathBuf,
    before: Snapshot,
    intended: Snapshot,
    after: Option<Snapshot>,
    pictures_before: PictureSnapshot,
    pictures_intended: PictureSnapshot,
    pictures_after: Option<PictureSnapshot>,
}

impl Pending {
    /// From a `before` record: the state before, and the intended state after.
    fn new(
        path: EncodedPath,
        tags: BTreeMap<String, Vec<String>>,
        changes: BTreeMap<String, Vec<String>>,
        pictures: PictureSnapshot,
        picture_changes: PictureSnapshot,
    ) -> Result<Self, String> {
        let before = decode_snapshot(tags)?;
        let mut intended = before.clone();
        for (name, values) in changes {
            set(&mut intended, decode_key(&name)?, values);
        }
        Ok(Self {
            path: path.decode()?,
            before,
            intended,
            after: None,
            pictures_before: pictures,
            pictures_intended: picture_changes,
            pictures_after: None,
        })
    }
}

impl Pending {
    /// The finished record, counted in `summary` as written or interrupted. An
    /// interrupted file's state after is taken to be the intended one.
    fn finish(self, summary: &mut BatchSummary) -> FileRecord {
        if self.after.is_some() {
            summary.files += 1;
        } else {
            summary.interrupted += 1;
        }
        FileRecord {
            path: self.path,
            before: self.before,
            after: self.after.unwrap_or(self.intended),
            pictures_before: self.pictures_before,
            pictures_after: self.pictures_after.unwrap_or(self.pictures_intended),
        }
    }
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
            let mut writer = BatchWriter {
                id,
                path,
                file,
                pictures: PictureStore::new(&self.dir),
            };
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
        let mut ids = self.batch_ids()?;
        ids.reverse();
        ids.iter()
            .map(|id| self.load(id).map(|batch| batch.summary))
            .collect()
    }

    /// The IDs of every batch file, oldest first.
    fn batch_ids(&self) -> Result<Vec<BatchId>, JournalError> {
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
        ids.sort_unstable();
        Ok(ids)
    }

    /// How long the apps keep undo history: 90 days.
    pub const DEFAULT_RETENTION: Duration = Duration::from_hours(90 * 24);

    /// Delete batches applied more than `keep` ago, and the saved pictures only they
    /// referred to. The apps call this at start with [`Journal::DEFAULT_RETENTION`].
    ///
    /// # Errors
    /// As for [`Journal::prune_before`].
    pub fn prune(&self, keep: Duration) -> Result<PruneSummary, JournalError> {
        let cutoff = SystemTime::now().checked_sub(keep).unwrap_or(UNIX_EPOCH);
        self.prune_before(cutoff)
    }

    /// Delete batches applied before `cutoff`, then every saved picture that no remaining
    /// batch refers to. Undoing a batch writes a newer one, so a kept batch never depends
    /// on a deleted one. A damaged batch file is deleted by the time in its name, as it
    /// couldn't be undone anyway.
    ///
    /// Safe to run while another process applies a changeset: a picture saved (or reused)
    /// within the last hour is kept even if nothing refers to it yet.
    ///
    /// # Errors
    /// [`JournalError::Io`] if the journal can't be listed or a file can't be deleted.
    pub fn prune_before(&self, cutoff: SystemTime) -> Result<PruneSummary, JournalError> {
        /// How long a just-saved picture may wait for the record naming it.
        const SETTLE: Duration = Duration::from_hours(1);

        let mut summary = PruneSummary::default();
        let mut keep = HashSet::new();
        for id in self.batch_ids()? {
            let path = self.batch_path(&id);
            let read = match read_records(&path, &id) {
                Ok(records) => match records.first() {
                    Some(Record::Batch { created, .. }) => {
                        if UNIX_EPOCH + Duration::from_secs(*created) >= cutoff {
                            keep.extend(records.iter().flat_map(referred_pictures));
                            continue;
                        }
                        Ok(())
                    }
                    _ => Err(JournalError::Corrupt {
                        path: path.clone(),
                        line: 1,
                        message: "missing batch header".into(),
                    }),
                },
                // Deleted since it was listed, by another prune.
                Err(JournalError::UnknownBatch(_)) => continue,
                Err(e) => Err(e),
            };
            // A damaged batch can't be undone: delete it once its name says it's old.
            if let Err(e) = read
                && id.created().is_none_or(|t| t >= cutoff)
            {
                summary.unreadable.push(e);
                continue;
            }
            let size = fs::metadata(&path).map_or(0, |m| m.len());
            match fs::remove_file(&path) {
                Ok(()) => {
                    summary.bytes += size;
                    summary.batches.push(id);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err(&path)(e)),
            }
        }
        if summary.unreadable.is_empty() {
            let settled = SystemTime::now().checked_sub(SETTLE).unwrap_or(UNIX_EPOCH);
            let pruned = pictures::prune(&self.dir, &keep, settled)
                .map_err(io_err(&self.dir.join(pictures::DIR)))?;
            summary.pictures = pruned.files;
            summary.bytes += pruned.bytes;
        }
        Ok(summary)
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
            picture_conflicts: Vec::new(),
            lost_pictures: Vec::new(),
            folder_conflicts: Vec::new(),
            lost_folder_images: Vec::new(),
            renames: Renames::exact(common_ancestor(&batch.moves)),
            move_conflicts: Vec::new(),
            interrupted_moves: Vec::new(),
            unreadable: Vec::new(),
            already_undone_by: batch.summary.undone_by,
        };
        let saved = PictureStore::new(&self.dir);
        for record in batch.files {
            let FileRecord {
                path,
                before,
                after,
                pictures_before,
                pictures_after,
            } = record;
            let current = match store.read(&path) {
                Ok(current) => snapshot(&current),
                Err(error) => {
                    plan.unreadable.push((path, error));
                    continue;
                }
            };
            if !pictures_before.is_empty() || !pictures_after.is_empty() {
                let current = match store.read_pictures(&path) {
                    Ok(current) => current,
                    Err(error) => {
                        plan.unreadable.push((path, error));
                        continue;
                    }
                };
                undo_pictures(
                    &mut plan,
                    &path,
                    &saved,
                    &pictures_before,
                    &pictures_after,
                    &current,
                );
            }
            let keys: BTreeSet<&TagKey> = before.keys().chain(after.keys()).collect();
            let get = |s: &Snapshot, key: &TagKey| s.get(key).cloned().unwrap_or_default();
            let mut conflicts = Vec::new();
            for key in keys {
                let (old, new, now) = (get(&before, key), get(&after, key), get(&current, key));
                if old == new {
                    continue;
                }
                if now == new {
                    plan.changes
                        .set(path.clone(), key.clone(), old, Source::Undo);
                } else if now != old {
                    conflicts.push(key.clone());
                }
            }
            if !conflicts.is_empty() {
                plan.conflicts.push((path, conflicts));
            }
        }
        for (file, before, after) in batch.folders {
            undo_folder(&mut plan, file, &saved, before.as_ref(), after.as_ref());
        }
        for (from, to) in batch.moves {
            undo_move(&mut plan, from, to);
        }
        Ok(plan)
    }

    fn load(&self, id: &BatchId) -> Result<Batch, JournalError> {
        let path = self.batch_path(id);
        let records = read_records(&path, id)?;
        let corrupt = |line: usize, message: String| JournalError::Corrupt {
            path: path.clone(),
            line,
            message,
        };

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

        let mut folders = Vec::new();
        let mut moves = Vec::new();
        // Per path: tags before, and tags after (recorded, or reconstructed from the
        // intended changes when the write's outcome wasn't recorded).
        let mut files: Vec<Pending> = Vec::new();
        for (i, record) in records {
            let line = i + 1;
            match record {
                Record::Before {
                    path,
                    tags,
                    changes,
                    pictures,
                    picture_changes,
                } => files.push(
                    Pending::new(path, tags, changes, pictures, picture_changes)
                        .map_err(|m| corrupt(line, m))?,
                ),
                Record::After {
                    path,
                    tags,
                    pictures,
                } => {
                    let path = path.decode().map_err(|m| corrupt(line, m))?;
                    let after = decode_snapshot(tags).map_err(|m| corrupt(line, m))?;
                    let entry = files
                        .iter_mut()
                        .rev()
                        .find(|p| p.path == path && p.after.is_none())
                        .ok_or_else(|| corrupt(line, "result without a prior record".into()))?;
                    entry.after = Some(after);
                    entry.pictures_after = Some(pictures);
                }
                Record::Folder {
                    path,
                    before,
                    after,
                } => {
                    let file = path.decode().map_err(|m| corrupt(line, m))?;
                    summary.files += 1;
                    folders.push((file, before, after));
                }
                Record::Moved { from, to } => {
                    let from = from.decode().map_err(|m| corrupt(line, m))?;
                    let to = to.decode().map_err(|m| corrupt(line, m))?;
                    summary.files += 1;
                    moves.push((from, to));
                }
                Record::Undone { by } => summary.undone_by = Some(parse_id(line, by)?),
                Record::Batch { .. } => return Err(corrupt(line, "second batch header".into())),
            }
        }

        let files = files.into_iter().map(|p| p.finish(&mut summary)).collect();
        Ok(Batch {
            summary,
            files,
            folders,
            moves,
        })
    }
}

/// Add to `plan` what putting a moved file back takes: moving it back, if it's still
/// where the batch put it and its old name is free.
fn undo_move(plan: &mut UndoPlan, from: PathBuf, to: PathBuf) {
    match (fs::symlink_metadata(&from), fs::symlink_metadata(&to)) {
        (Err(_), Ok(now)) if now.is_file() => {
            plan.renames.propose(to, from, Source::Undo);
        }
        // Never moved (the move failed or was skipped): nothing to do.
        (Ok(_), Err(_)) => {}
        (Ok(old), Ok(new)) if same_file(&old, &new) => plan.interrupted_moves.push((from, to)),
        _ => plan.move_conflicts.push((from, to)),
    }
}

/// The deepest folder holding every path in `moves`: the bound undo's moves must stay in.
fn common_ancestor(moves: &[(PathBuf, PathBuf)]) -> PathBuf {
    let mut paths = moves.iter().flat_map(|(a, b)| [a, b]);
    let Some(first) = paths.next() else {
        return PathBuf::new();
    };
    let mut common = first.parent().unwrap_or(Path::new("")).to_owned();
    for path in paths {
        while !path.starts_with(&common) {
            if !common.pop() {
                break;
            }
        }
    }
    common
}

/// Add to `plan` what restoring a folder image takes: its old content (or removing it, if
/// the batch created it), provided the file still holds what the batch wrote. If it still
/// holds the old content, the write never happened and there's nothing to do.
fn undo_folder(
    plan: &mut UndoPlan,
    file: PathBuf,
    saved: &PictureStore,
    before: Option<&PictureRef>,
    after: Option<&PictureRef>,
) {
    let now = match folder::current(&file) {
        Ok(now) => now,
        Err(error) => {
            plan.unreadable.push((file, error.into_tag_error()));
            return;
        }
    };
    if folder::matches(now.as_ref(), before) {
        return;
    }
    if !folder::matches(now.as_ref(), after) {
        plan.folder_conflicts.push(file);
        return;
    }
    match before.map(|r| saved.get(r)) {
        Some(Some(old)) => plan.changes.restore_folder_image(file, Some(old)),
        Some(None) => plan.lost_folder_images.push(file),
        None => plan.changes.restore_folder_image(file, None),
    }
}

/// Add to `plan` what restoring a file's pictures takes: for each kind the batch changed,
/// put back the saved pictures if the file still holds what the batch wrote.
fn undo_pictures(
    plan: &mut UndoPlan,
    path: &Path,
    saved: &PictureStore,
    before: &PictureSnapshot,
    after: &PictureSnapshot,
    current: &[(PictureKind, Picture)],
) {
    let kinds: BTreeSet<PictureKind> = before.keys().chain(after.keys()).copied().collect();
    let mut conflicts = Vec::new();
    for kind in kinds {
        let empty = Vec::new();
        let (old, new) = (
            before.get(&kind).unwrap_or(&empty),
            after.get(&kind).unwrap_or(&empty),
        );
        if old == new {
            continue;
        }
        let now: Vec<PictureRef> = current
            .iter()
            .filter(|(k, _)| *k == kind)
            .map(|(_, p)| p.to_ref())
            .collect();
        if now == *new {
            match old.iter().map(|r| saved.get(r)).collect::<Option<Vec<_>>>() {
                Some(pictures) => {
                    plan.changes
                        .set_pictures(path, kind, pictures, Source::Undo);
                }
                None => plan.lost_pictures.push((path.to_owned(), kind)),
            }
        } else if now != *old {
            conflicts.push(kind);
        }
    }
    if !conflicts.is_empty() {
        plan.picture_conflicts.push((path.to_owned(), conflicts));
    }
}

/// A batch file's records. A crash can leave the final line half-written; everything
/// before it stands.
/// The hashes of the pictures a record refers to.
fn referred_pictures(record: &Record) -> Vec<PictureHash> {
    let snapshots: Vec<&PictureSnapshot> = match record {
        Record::Before {
            pictures,
            picture_changes,
            ..
        } => vec![pictures, picture_changes],
        Record::After { pictures, .. } => vec![pictures],
        Record::Folder { before, after, .. } => {
            return before.iter().chain(after).map(|r| r.hash).collect();
        }
        Record::Batch { .. } | Record::Moved { .. } | Record::Undone { .. } => Vec::new(),
    };
    snapshots
        .into_iter()
        .flat_map(BTreeMap::values)
        .flatten()
        .map(|r| r.hash)
        .collect()
}

fn read_records(path: &Path, id: &BatchId) -> Result<Vec<Record>, JournalError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(JournalError::UnknownBatch(id.clone()));
        }
        Err(e) => return Err(io_err(path)(e)),
    };
    let lines: Vec<String> = BufReader::new(file)
        .lines()
        .collect::<Result<_, _>>()
        .map_err(io_err(path))?;
    let last = lines.len();
    let mut records = Vec::with_capacity(last);
    for (i, line) in lines.iter().enumerate() {
        match serde_json::from_str::<Record>(line) {
            Ok(record) => records.push(record),
            Err(_) if i + 1 == last && i > 0 => break,
            Err(e) => {
                return Err(JournalError::Corrupt {
                    path: path.to_owned(),
                    line: i + 1,
                    message: e.to_string(),
                });
            }
        }
    }
    Ok(records)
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
}
