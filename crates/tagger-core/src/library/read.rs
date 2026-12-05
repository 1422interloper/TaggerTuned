//! Reading many files' tags in parallel.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;

use crate::store::{FileTags, TagError, TagStore};

/// Upper bound on reader threads. Tag reads are small reads near the start of each file,
/// so more threads mostly help hide latency; past this, a spinning disk or a network share
/// just thrashes.
const MAX_THREADS: usize = 8;

/// How many threads to use for `jobs` independent jobs.
pub(super) fn threads_for(jobs: usize) -> usize {
    thread::available_parallelism()
        .map_or(1, usize::from)
        .min(MAX_THREADS)
        .min(jobs.max(1))
}

/// Reported by a scan after each file is read.
#[derive(Debug)]
pub struct ScanProgress<'a> {
    /// Files read so far, including this one.
    pub done: usize,
    /// Files to read.
    pub total: usize,
    /// The file just read.
    pub path: &'a Path,
}

/// Read every path, calling `progress` on this thread as results come in. Returns `None` if
/// `progress` asked to stop. Results are in the order of `paths`.
pub(super) fn read_all(
    paths: &[PathBuf],
    store: &(impl TagStore + Sync),
    mut progress: impl FnMut(ScanProgress<'_>) -> ControlFlow<()>,
) -> Option<Vec<Result<FileTags, TagError>>> {
    let total = paths.len();
    let threads = threads_for(total);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let mut results: Vec<Option<Result<FileTags, TagError>>> = Vec::new();
    results.resize_with(total, || None);

    thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for _ in 0..threads {
            let tx = tx.clone();
            let (next, stop) = (&next, &stop);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = paths.get(i) else { break };
                    if tx.send((i, store.read(path))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        for (done, (i, result)) in rx.into_iter().enumerate() {
            results[i] = Some(result);
            let flow = progress(ScanProgress {
                done: done + 1,
                total,
                path: &paths[i],
            });
            if flow.is_break() {
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    results.into_iter().collect()
}
