//! Moving and renaming files, with the same preview, journal and undo as tag edits.
//!
//! Renames are kept apart from tag changes: a [`Renames`] holds only moves, so a library
//! is never retagged and moved in one batch (retag, rescan, then move).
//!
//! A move never replaces an existing file. It's a hard link to the new name followed by
//! removing the old one, which refuses an existing target; on a filesystem without hard
//! links the move fails and is reported, and nothing is lost.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::ops::ControlFlow;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use super::journal::BatchWriter;
use super::{ApplyOptions, BatchId, Journal, JournalError, Source};
use crate::library::is_audio;

/// Extensions of files that belong to one track (same name, different extension) and
/// follow it when it moves.
const SIDECAR_EXTENSIONS: &[&str] = &["lrc", "cue", "log", "txt", "nfo", "md5", "ffp", "accurip"];

/// Proposed moves, by current path, not yet checked against the disk. A later proposal for
/// the same file replaces an earlier one.
///
/// Build one by hand with [`Renames::propose`], or from a template with
/// [`crate::naming::renames`]. Moves must stay inside the library root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renames {
    root: PathBuf,
    moves: BTreeMap<PathBuf, (PathBuf, Source)>,
    /// Whether sidecars and folder files follow the tracks ([`Renames::new`]), or only the
    /// moves given are made (undo, which lists every file it moved).
    follow: bool,
}

/// One file to move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// Where it is.
    pub from: PathBuf,
    /// Where it goes.
    pub to: PathBuf,
    /// Why it moves.
    pub kind: MoveKind,
    /// Who proposed it (for a sidecar or folder file, whoever proposed the track's move).
    pub source: Source,
}

/// Why a file moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MoveKind {
    /// It was proposed.
    Track,
    /// It shares a moving track's name (`06 Song.lrc` beside `06 Song.flac`) and follows it.
    Sidecar,
    /// It's in a folder whose tracks all move to one new folder, and goes with them: cover
    /// images, `.cue` and `.log` files, booklets.
    FolderFile,
}

/// Why a proposed move won't be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// The file isn't there, or isn't a regular file.
    Missing,
    /// The file or its new path is outside the library root.
    OutsideRoot,
    /// Something already exists at the new path, and isn't moving away in this batch.
    TargetExists,
    /// Another proposed move has the same new path.
    SameTarget,
    /// The move is part of a cycle, such as two files swapping names. Rename one of them
    /// to something else first.
    Cycle,
}

/// Why a file in a moving track's folder stays where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StayReason {
    /// Its new path is already taken.
    TargetTaken,
    /// The folder's tracks don't all go to one new folder (some stay, or they split up), so
    /// it's unclear where it belongs.
    TracksSplit,
    /// It's a folder; folders inside a track folder are left alone.
    Subfolder,
}

/// What [`Renames::preview`] found: the moves to make, in a safe order, and everything a
/// person should know before applying them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenamePreview {
    /// The moves, in the order they'll be made: a file moving into a name another file is
    /// vacating waits for that file.
    pub moves: Vec<Move>,
    /// Proposed moves that won't be made: `(from, to, why)`.
    pub refused: Vec<(PathBuf, PathBuf, Refusal)>,
    /// Files beside moving tracks that stay put.
    pub staying: Vec<(PathBuf, StayReason)>,
    /// Folders that will be left empty. They're not deleted.
    pub emptied: Vec<PathBuf>,
}

impl RenamePreview {
    /// Whether there's nothing to move.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.moves.is_empty()
    }
}

impl Renames {
    /// No moves yet, within `root`. Sidecars and folder files follow their tracks.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            moves: BTreeMap::new(),
            follow: true,
        }
    }

    /// Only the moves given, nothing following: for undo, which lists every file.
    pub(super) fn exact(root: impl Into<PathBuf>) -> Self {
        Self {
            follow: false,
            ..Self::new(root)
        }
    }

    /// The library root every move must stay inside.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Propose moving `from` to `to` (both absolute).
    pub fn propose(
        &mut self,
        from: impl Into<PathBuf>,
        to: impl Into<PathBuf>,
        source: Source,
    ) -> &mut Self {
        self.moves.insert(from.into(), (to.into(), source));
        self
    }

    /// Drop the proposal for a file. Returns whether there was one.
    pub fn discard(&mut self, from: &Path) -> bool {
        self.moves.remove(from).is_some()
    }

    /// Number of proposed moves.
    #[must_use]
    pub fn len(&self) -> usize {
        self.moves.len()
    }

    /// Whether nothing is proposed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.moves.is_empty()
    }

    /// The proposals: `(from, to, source)`.
    pub fn iter(&self) -> impl Iterator<Item = (&Path, &Path, Source)> {
        self.moves
            .iter()
            .map(|(from, (to, source))| (from.as_path(), to.as_path(), *source))
    }

    /// Check every proposal against the disk and work out the moves. Moves that don't
    /// change the path drop out. To leave a file out, [`Renames::discard`] it and preview
    /// again.
    #[must_use]
    pub fn preview(&self) -> RenamePreview {
        Planner::new(self).plan()
    }
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Whether `path` is strictly inside `root`, both by name and once symbolic links in the
/// part that exists are resolved.
fn inside(root: &Path, real_root: Option<&Path>, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(root) else {
        return false;
    };
    if rest.as_os_str().is_empty() || !rest.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return false;
    }
    let Some(real_root) = real_root else {
        return false;
    };
    let mut existing = path.parent();
    while let Some(dir) = existing {
        if let Ok(real) = fs::canonicalize(dir) {
            return real.starts_with(real_root);
        }
        existing = dir.parent();
    }
    false
}

/// Entries of a folder, sorted, skipping names starting with a dot (hidden files, our own
/// temporary files).
fn visible_entries(dir: &Path) -> Vec<(PathBuf, bool)> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<(PathBuf, bool)> = read
        .filter_map(Result::ok)
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .filter_map(|e| {
            let kind = e.file_type().ok()?;
            Some((e.path(), kind.is_dir()))
        })
        .collect();
    entries.sort();
    entries
}

fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| list.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

struct Planner<'a> {
    renames: &'a Renames,
    preview: RenamePreview,
    /// Paths a following file mustn't take: every source and target so far.
    taken: HashSet<PathBuf>,
}

impl<'a> Planner<'a> {
    fn new(renames: &'a Renames) -> Self {
        Self {
            renames,
            preview: RenamePreview::default(),
            taken: HashSet::new(),
        }
    }

    fn refuse(&mut self, from: &Path, to: &Path, why: Refusal) {
        self.preview
            .refused
            .push((from.to_owned(), to.to_owned(), why));
    }

    fn plan(mut self) -> RenamePreview {
        let root = &self.renames.root;
        let real_root = fs::canonicalize(root).ok();

        let mut accepted: BTreeMap<PathBuf, (PathBuf, Source)> = BTreeMap::new();
        for (from, (to, source)) in &self.renames.moves {
            if from == to {
                continue;
            }
            let in_root = |p: &Path| inside(root, real_root.as_deref(), p);
            if !in_root(from) || !in_root(to) {
                self.refuse(from, to, Refusal::OutsideRoot);
            } else if !is_file(from) {
                self.refuse(from, to, Refusal::Missing);
            } else {
                accepted.insert(from.clone(), (to.clone(), *source));
            }
        }

        // Two moves to one path: neither is made.
        let mut by_target: HashMap<PathBuf, usize> = HashMap::new();
        for (to, _) in accepted.values() {
            *by_target.entry(to.clone()).or_default() += 1;
        }
        let shared: Vec<PathBuf> = accepted
            .iter()
            .filter(|(_, (to, _))| by_target[to] > 1)
            .map(|(from, _)| from.clone())
            .collect();
        for from in shared {
            let (to, _) = accepted.remove(&from).expect("listed above");
            self.refuse(&from, &to, Refusal::SameTarget);
        }

        // A target that exists must be vacated by another move in this batch. Refusing one
        // move can strand another that waited for it, so repeat until nothing changes.
        loop {
            let blocked: Vec<PathBuf> = accepted
                .iter()
                .filter(|(_, (to, _))| exists(to) && !accepted.contains_key(to))
                .map(|(from, _)| from.clone())
                .collect();
            if blocked.is_empty() {
                break;
            }
            for from in blocked {
                let (to, _) = accepted.remove(&from).expect("listed above");
                self.refuse(&from, &to, Refusal::TargetExists);
            }
        }

        // Order: each move after the one vacating its target. Targets are unique, so moves
        // form chains; whatever isn't reached from a chain's head is a cycle.
        let by_to: HashMap<&PathBuf, &PathBuf> =
            accepted.iter().map(|(from, (to, _))| (to, from)).collect();
        let mut ordered: Vec<PathBuf> = Vec::new();
        for (from, (to, _)) in &accepted {
            if accepted.contains_key(to) {
                continue; // waits for another move: not a head
            }
            let mut next = Some(from);
            while let Some(from) = next {
                ordered.push(from.clone());
                next = by_to.get(from).copied();
            }
        }
        let reached: HashSet<&PathBuf> = ordered.iter().collect();
        let cycles: Vec<(PathBuf, PathBuf)> = accepted
            .iter()
            .filter(|(from, _)| !reached.contains(from))
            .map(|(from, (to, _))| (from.clone(), to.clone()))
            .collect();
        for (from, to) in &cycles {
            self.refuse(from, to, Refusal::Cycle);
        }

        let tracks: Vec<Move> = ordered
            .into_iter()
            .map(|from| {
                let (to, source) = accepted[&from].clone();
                Move {
                    from,
                    to,
                    kind: MoveKind::Track,
                    source,
                }
            })
            .collect();
        for m in &tracks {
            self.taken.insert(m.from.clone());
            self.taken.insert(m.to.clone());
        }
        self.preview.moves.clone_from(&tracks);
        if self.renames.follow {
            self.follow(&tracks);
        }
        self.find_emptied(&tracks);
        self.preview
    }

    /// Add the sidecars and folder files that go with the tracks.
    fn follow(&mut self, tracks: &[Move]) {
        let moving: HashMap<&Path, &Move> = tracks.iter().map(|m| (m.from.as_path(), m)).collect();
        let mut handled: HashSet<PathBuf> = HashSet::new();
        let mut folders: BTreeMap<&Path, Vec<&Move>> = BTreeMap::new();
        for m in tracks {
            folders
                .entry(m.from.parent().unwrap_or(Path::new("")))
                .or_default()
                .push(m);
        }

        for (dir, moves) in &folders {
            let entries = visible_entries(dir);
            for m in moves {
                let stem = m.from.file_stem();
                for (path, is_dir) in &entries {
                    let sidecar = !is_dir
                        && path.file_stem() == stem
                        && *path != m.from
                        && has_extension(path, SIDECAR_EXTENSIONS)
                        && !moving.contains_key(path.as_path());
                    if !sidecar {
                        continue;
                    }
                    handled.insert(path.clone());
                    let to = m.to.with_extension(path.extension().unwrap_or_default());
                    self.follow_one(path, to, MoveKind::Sidecar, m.source);
                }
            }

            let targets: BTreeSet<&Path> = moves
                .iter()
                .map(|m| m.to.parent().unwrap_or(Path::new("")))
                .collect();
            if targets.iter().all(|t| t == dir) {
                continue; // renamed in place: the folder's other files stay with them
            }
            let all_audio_moves = entries
                .iter()
                .filter(|(p, is_dir)| !is_dir && is_audio(p))
                .all(|(p, _)| moving.contains_key(p.as_path()));
            let together = targets.len() == 1 && all_audio_moves;
            let source = moves[0].source;
            for (path, is_dir) in &entries {
                if moving.contains_key(path.as_path()) || handled.contains(path) {
                    continue;
                }
                if *is_dir {
                    self.preview
                        .staying
                        .push((path.clone(), StayReason::Subfolder));
                } else if !together {
                    if !is_audio(path) {
                        self.preview
                            .staying
                            .push((path.clone(), StayReason::TracksSplit));
                    }
                } else {
                    let target = targets.first().expect("one target");
                    let to = target.join(path.file_name().unwrap_or_default());
                    self.follow_one(path, to, MoveKind::FolderFile, source);
                }
            }
        }
    }

    fn follow_one(&mut self, from: &Path, to: PathBuf, kind: MoveKind, source: Source) {
        if self.taken.contains(&to) || exists(&to) {
            self.preview
                .staying
                .push((from.to_owned(), StayReason::TargetTaken));
            return;
        }
        self.taken.insert(from.to_owned());
        self.taken.insert(to.clone());
        self.preview.moves.push(Move {
            from: from.to_owned(),
            to,
            kind,
            source,
        });
    }

    /// Note the folders every entry of which moves away.
    fn find_emptied(&mut self, tracks: &[Move]) {
        let sources: HashSet<&Path> = self
            .preview
            .moves
            .iter()
            .map(|m| m.from.as_path())
            .collect();
        let targets: HashSet<&Path> = self
            .preview
            .moves
            .iter()
            .filter_map(|m| m.to.parent())
            .collect();
        let dirs: BTreeSet<&Path> = tracks.iter().filter_map(|m| m.from.parent()).collect();
        for dir in dirs {
            if targets.contains(dir) {
                continue;
            }
            let Ok(read) = fs::read_dir(dir) else {
                continue;
            };
            let emptied = read
                .filter_map(Result::ok)
                .all(|e| sources.contains(e.path().as_path()));
            if emptied {
                self.preview.emptied.push(dir.to_owned());
            }
        }
    }
}

/// What happened to one move.
#[derive(Debug)]
#[non_exhaustive]
pub enum MoveOutcome {
    /// Moved.
    Moved,
    /// Not moved: the file is gone or something now exists at the new path, since the
    /// preview was made. Preview again to see the current state.
    Changed,
    /// Not moved, or (if the old name couldn't be removed) left under both names.
    Failed(io::Error),
}

/// What happened when a rename preview was applied.
#[derive(Debug, Default)]
pub struct RenameReport {
    /// The journal batch, if anything was moved.
    pub batch: Option<BatchId>,
    /// Each move tried, in order.
    pub moves: Vec<(Move, MoveOutcome)>,
    /// Set if the journal couldn't be written. Moving stopped there, since later moves
    /// couldn't have been undone.
    pub stopped: Option<JournalError>,
    /// Whether the caller cancelled part-way. Moves already made stay made, and are in the
    /// journal.
    pub cancelled: bool,
}

impl RenameReport {
    /// Number of files moved.
    #[must_use]
    pub fn moved(&self) -> usize {
        self.moves
            .iter()
            .filter(|(_, o)| matches!(o, MoveOutcome::Moved))
            .count()
    }
}

/// Reported after each move by [`apply_renames_with_progress`].
#[derive(Debug)]
pub struct RenameProgress<'a> {
    /// Moves handled so far, including this one.
    pub done: usize,
    /// Moves in the preview.
    pub total: usize,
    /// The move just handled.
    pub step: &'a Move,
    /// What happened.
    pub outcome: &'a MoveOutcome,
}

/// Make the moves in `preview`, in order, each recorded in the journal (flushed to disk)
/// before it's made. A move whose file has gone, or whose new path has been taken, since
/// the preview is skipped as [`MoveOutcome::Changed`]. Folders are created as needed;
/// none are deleted.
///
/// Afterwards, pass both the old and new paths to [`crate::library::Library::refresh`] so
/// the index drops the one and reads the other.
#[must_use = "the report says which moves failed"]
pub fn apply_renames(
    preview: &RenamePreview,
    journal: &Journal,
    options: &ApplyOptions,
) -> RenameReport {
    apply_renames_with_progress(preview, journal, options, |_| ControlFlow::Continue(()))
}

/// [`apply_renames`], calling `progress` after each move. Returning
/// [`ControlFlow::Break`] stops before the next one.
pub fn apply_renames_with_progress(
    preview: &RenamePreview,
    journal: &Journal,
    options: &ApplyOptions,
    mut progress: impl FnMut(RenameProgress<'_>) -> ControlFlow<()>,
) -> RenameReport {
    let mut report = RenameReport::default();
    let mut batch: Option<BatchWriter> = None;
    let total = preview.moves.len();
    for (i, step) in preview.moves.iter().enumerate() {
        let outcome = match move_one(step, journal, options, &mut batch) {
            Ok(outcome) => outcome,
            Err(error) => {
                report.stopped = Some(error);
                break;
            }
        };
        let flow = progress(RenameProgress {
            done: i + 1,
            total,
            step,
            outcome: &outcome,
        });
        report.moves.push((step.clone(), outcome));
        if flow.is_break() && i + 1 < total {
            report.cancelled = true;
            break;
        }
    }
    report.batch = batch.map(|b| b.id().clone());
    if let (Some(undone), Some(by), None) = (&options.undoes, &report.batch, &report.stopped)
        && let Err(error) = journal.mark_undone(undone, by)
    {
        report.stopped = Some(error);
    }
    report
}

fn move_one(
    step: &Move,
    journal: &Journal,
    options: &ApplyOptions,
    batch: &mut Option<BatchWriter>,
) -> Result<MoveOutcome, JournalError> {
    let Move { from, to, .. } = step;
    if !is_file(from) || exists(to) {
        return Ok(MoveOutcome::Changed);
    }
    if let Some(parent) = to.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        return Ok(MoveOutcome::Failed(error));
    }
    let writer = match batch {
        Some(writer) => writer,
        None => batch.insert(journal.begin(options.label.as_deref(), options.undoes.as_ref())?),
    };
    writer.moved(from, to)?;
    match fs::hard_link(from, to) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(MoveOutcome::Changed),
        Err(e) => return Ok(MoveOutcome::Failed(e)),
    }
    sync_parent(to);
    if let Err(error) = fs::remove_file(from) {
        return Ok(MoveOutcome::Failed(error));
    }
    sync_parent(from);
    Ok(MoveOutcome::Moved)
}

/// Flush a folder's entries so a move survives a crash. Best effort: the move itself has
/// already happened, and not every filesystem can sync a folder.
fn sync_parent(path: &Path) {
    if let Some(parent) = path.parent() {
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
}

/// Whether two paths name the same file (an interrupted move leaves both names).
pub(super) fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("tagger-rename-unit-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(fs::canonicalize(dir).unwrap())
        }

        fn file(&self, rel: &str) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, rel).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn refusals(preview: &RenamePreview) -> Vec<(String, Refusal)> {
        preview
            .refused
            .iter()
            .map(|(from, _, why)| (from.file_name().unwrap().to_string_lossy().into(), *why))
            .collect()
    }

    #[test]
    #[allow(clippy::many_single_char_names)] // paths named after their files
    fn chains_are_ordered_and_cycles_refused() {
        let d = Dir::new();
        let (a, b, c) = (d.file("a.flac"), d.file("b.flac"), d.file("c.flac"));
        let (x, y) = (d.file("x.flac"), d.file("y.flac"));
        let mut r = Renames::new(&d.0);
        r.propose(&a, &b, Source::Manual)
            .propose(&b, &c, Source::Manual)
            .propose(&c, d.0.join("d.flac"), Source::Manual)
            .propose(&x, &y, Source::Manual)
            .propose(&y, &x, Source::Manual);
        let p = r.preview();
        let order: Vec<_> = p.moves.iter().map(|m| m.from.clone()).collect();
        assert_eq!(order, [c, b, a]);
        let mut why = refusals(&p);
        why.sort_by(|l, r| l.0.cmp(&r.0));
        assert_eq!(
            why,
            [
                ("x.flac".into(), Refusal::Cycle),
                ("y.flac".into(), Refusal::Cycle)
            ]
        );
    }

    #[test]
    #[allow(clippy::many_single_char_names)] // paths named after their files
    fn existing_targets_refuse_and_cascade() {
        let d = Dir::new();
        let (a, b, taken) = (d.file("a.flac"), d.file("b.flac"), d.file("taken.flac"));
        let (s, t) = (d.file("s.flac"), d.file("t.flac"));
        let mut r = Renames::new(&d.0);
        r.propose(&a, &b, Source::Manual)
            .propose(&b, &taken, Source::Manual)
            .propose(&s, d.0.join("same.flac"), Source::Manual)
            .propose(&t, d.0.join("same.flac"), Source::Manual)
            .propose(d.0.join("gone.flac"), d.0.join("g.flac"), Source::Manual)
            .propose(&a, &a, Source::Manual); // replaces a → b: a no-op
        let p = r.preview();
        assert!(p.moves.is_empty());
        let mut why = refusals(&p);
        why.sort_by(|l, r| l.0.cmp(&r.0));
        assert_eq!(
            why,
            [
                ("b.flac".into(), Refusal::TargetExists),
                ("gone.flac".into(), Refusal::Missing),
                ("s.flac".into(), Refusal::SameTarget),
                ("t.flac".into(), Refusal::SameTarget),
            ]
        );
    }

    #[test]
    fn nothing_leaves_the_root() {
        let d = Dir::new();
        let a = d.file("lib/a.flac");
        let outside = d.file("elsewhere/x");
        std::os::unix::fs::symlink(outside.parent().unwrap(), d.0.join("lib/link")).unwrap();
        let mut r = Renames::new(d.0.join("lib"));
        r.propose(&a, d.0.join("lib/../b.flac"), Source::Manual)
            .propose(&a, d.0.join("lib/link/a.flac"), Source::Manual);
        let p = r.preview();
        assert_eq!(refusals(&p), [("a.flac".into(), Refusal::OutsideRoot)]);
        r.propose(&a, d.0.join("b.flac"), Source::Manual);
        assert_eq!(
            refusals(&r.preview()),
            [("a.flac".into(), Refusal::OutsideRoot)]
        );
        r.propose(&outside, d.0.join("lib/x"), Source::Manual);
        assert_eq!(r.preview().refused.len(), 2);
    }

    #[test]
    fn sidecars_and_folder_files_follow() {
        let d = Dir::new();
        let one = d.file("old/01 a.flac");
        let two = d.file("old/02 b.flac");
        let lrc = d.file("old/01 a.lrc");
        let cover = d.file("old/cover.jpg");
        let sub = d.file("old/Scans/1.png");
        let mut r = Renames::new(&d.0);
        r.propose(&one, d.0.join("new/01 A.flac"), Source::Manual)
            .propose(&two, d.0.join("new/02 B.flac"), Source::Manual);
        let p = r.preview();
        let moves: Vec<(PathBuf, MoveKind)> =
            p.moves.iter().map(|m| (m.to.clone(), m.kind)).collect();
        assert!(moves.contains(&(d.0.join("new/01 A.lrc"), MoveKind::Sidecar)));
        assert!(moves.contains(&(d.0.join("new/cover.jpg"), MoveKind::FolderFile)));
        assert_eq!(moves.len(), 4);
        assert_eq!(
            p.staying,
            [(sub.parent().unwrap().to_owned(), StayReason::Subfolder)]
        );
        assert!(p.emptied.is_empty(), "Scans stays, so old isn't emptied");
        let _ = (lrc, cover);
    }

    #[test]
    fn split_folders_keep_their_files() {
        let d = Dir::new();
        let one = d.file("old/01.flac");
        let two = d.file("old/02.flac");
        let cover = d.file("old/cover.jpg");
        let mut r = Renames::new(&d.0);
        r.propose(&one, d.0.join("x/01.flac"), Source::Manual)
            .propose(&two, d.0.join("y/02.flac"), Source::Manual);
        let p = r.preview();
        assert_eq!(p.moves.len(), 2);
        assert_eq!(p.staying, [(cover.clone(), StayReason::TracksSplit)]);

        // One track stays behind: the cover stays with it.
        let mut r = Renames::new(&d.0);
        r.propose(&one, d.0.join("x/01.flac"), Source::Manual);
        assert_eq!(r.preview().staying, [(cover, StayReason::TracksSplit)]);
    }

    #[test]
    fn emptied_folders_are_listed() {
        let d = Dir::new();
        let one = d.file("old/01.flac");
        let mut r = Renames::new(&d.0);
        r.propose(&one, d.0.join("new/01.flac"), Source::Manual);
        assert_eq!(r.preview().emptied, [d.0.join("old")]);
        d.file("old/.hidden");
        assert!(r.preview().emptied.is_empty(), "a hidden file keeps it");
    }
}
