//! A small on-disk cache of web service responses, so going over a large library again
//! doesn't repeat every request.
//!
//! One file per URL, named by a hash of it. Each file starts with a header holding the
//! time it was stored and the URL itself, which is checked on read, so two URLs with the
//! same hash can't be mixed up. Entries are written to a temporary file and renamed into
//! place, so a reader never sees half an entry. The cache is best-effort: anything
//! unreadable is treated as missing.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAGIC: &str = "TTCACHE1";
const ENTRY: &str = "cache";
const TEMP: &str = "tmp";
/// Temporary files older than this were left by a crash and are removed by `prune`.
const STALE_TEMP: Duration = Duration::from_secs(3600);

/// A directory of cached responses, each kept for `ttl`.
#[derive(Debug, Clone)]
pub struct DiskCache {
    dir: PathBuf,
    ttl: Duration,
}

impl DiskCache {
    /// Use `dir` (created if missing) and keep entries for `ttl`.
    ///
    /// # Errors
    /// If the directory can't be created.
    pub fn open(dir: impl Into<PathBuf>, ttl: Duration) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir, ttl })
    }

    /// The usual place for `service`'s cache: `$XDG_CACHE_HOME/taggertuned/<service>`,
    /// falling back to `~/.cache`. Inside the Flatpak, `XDG_CACHE_HOME` is the app's own
    /// cache folder.
    #[must_use]
    pub fn default_dir(service: &str) -> Option<PathBuf> {
        let absolute = |var: &str| {
            std::env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let base =
            absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|h| h.join(".cache")))?;
        Some(base.join("taggertuned").join(service))
    }

    /// The directory entries are kept in.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The stored response for `url`, unless it's missing, expired or unreadable.
    #[must_use]
    pub fn get(&self, url: &str) -> Option<Vec<u8>> {
        let bytes = fs::read(self.entry_path(url)).ok()?;
        let entry = Entry::parse(&bytes)?;
        (entry.url == url && self.fresh(entry.stored)).then(|| entry.body.to_vec())
    }

    /// Store `body` as the response for `url`.
    ///
    /// # Errors
    /// If the entry can't be written. Callers usually ignore this: the cache is an
    /// optimisation.
    pub fn put(&self, url: &str, body: &[u8]) -> io::Result<()> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        if url.contains('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a URL can't contain a line break",
            ));
        }
        let stored = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut bytes = format!("{MAGIC}\n{stored}\n{url}\n").into_bytes();
        bytes.extend_from_slice(body);

        let temp = self.dir.join(format!(
            ".{:016x}.{}.{}.{TEMP}",
            fnv1a(url),
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&temp, &bytes)?;
        fs::rename(&temp, self.entry_path(url)).inspect_err(|_| {
            let _ = fs::remove_file(&temp);
        })
    }

    /// Remove expired and unreadable entries, and temporary files a crash left behind.
    /// Returns how many files were removed.
    ///
    /// # Errors
    /// If the directory can't be listed. Files that can't be removed are skipped.
    pub fn prune(&self) -> io::Result<usize> {
        let mut removed = 0;
        for item in fs::read_dir(&self.dir)? {
            let Ok(item) = item else { continue };
            let path = item.path();
            let stale = match path.extension().and_then(|e| e.to_str()) {
                Some(ENTRY) => fs::read(&path)
                    .ok()
                    .and_then(|b| Entry::parse(&b).map(|e| !self.fresh(e.stored)))
                    .unwrap_or(true),
                Some(TEMP) => item
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > STALE_TEMP),
                _ => false,
            };
            if stale && fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn entry_path(&self, url: &str) -> PathBuf {
        self.dir.join(format!("{:016x}.{ENTRY}", fnv1a(url)))
    }

    /// Stored no longer than `ttl` ago (and not in the future: a clock that jumped back
    /// makes the entry stale rather than immortal).
    fn fresh(&self, stored: u64) -> bool {
        let stored = UNIX_EPOCH + Duration::from_secs(stored);
        SystemTime::now()
            .duration_since(stored)
            .is_ok_and(|age| age <= self.ttl)
    }
}

struct Entry<'a> {
    stored: u64,
    url: &'a str,
    body: &'a [u8],
}

impl<'a> Entry<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut rest = bytes;
        let mut line = || {
            let end = rest.iter().position(|&b| b == b'\n')?;
            let (head, tail) = rest.split_at(end);
            rest = &tail[1..];
            std::str::from_utf8(head).ok()
        };
        if line()? != MAGIC {
            return None;
        }
        let stored = line()?.parse().ok()?;
        let url = line()?;
        Some(Self {
            stored,
            url,
            body: rest,
        })
    }
}

/// 64-bit FNV-1a: stable across Rust versions and runs, unlike std's hasher, so a file
/// name means the same URL tomorrow.
fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tagger-mb-cache-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const URL: &str = "https://musicbrainz.org/ws/2/release/x?fmt=json";

    #[test]
    fn stores_and_reads_back() {
        let dir = Dir::new("roundtrip");
        let cache = DiskCache::open(&dir.0, Duration::from_secs(60)).unwrap();
        assert_eq!(cache.get(URL), None);
        cache.put(URL, b"{\"a\":\n1}").unwrap();
        assert_eq!(cache.get(URL).as_deref(), Some(&b"{\"a\":\n1}"[..]));
        assert_eq!(cache.get("https://musicbrainz.org/other"), None);
        cache.put(URL, b"newer").unwrap();
        assert_eq!(cache.get(URL).as_deref(), Some(&b"newer"[..]));
        assert!(cache.put("https://x/\nevil", b"").is_err());
    }

    #[test]
    fn expired_and_foreign_entries_are_misses_and_pruned() {
        let dir = Dir::new("expiry");
        let cache = DiskCache::open(&dir.0, Duration::from_secs(60)).unwrap();
        let path = cache.entry_path(URL);
        fs::write(&path, format!("{MAGIC}\n0\n{URL}\nbody")).unwrap();
        assert_eq!(cache.get(URL), None, "stored in 1970");

        // An entry whose header names another URL (a hash collision) is never served.
        fs::write(
            &path,
            format!("{MAGIC}\n{}\nhttps://other/\nbody", u64::MAX / 2),
        )
        .unwrap();
        assert_eq!(cache.get(URL), None, "stored in the future, other URL");

        fs::write(dir.0.join("junk.cache"), "not an entry").unwrap();
        fs::write(dir.0.join("notes.txt"), "left alone").unwrap();
        cache.put("https://musicbrainz.org/fresh", b"x").unwrap();
        assert_eq!(cache.prune().unwrap(), 2);
        assert!(dir.0.join("notes.txt").exists());
        assert!(cache.get("https://musicbrainz.org/fresh").is_some());
    }

    #[test]
    fn hash_is_stable() {
        assert_eq!(fnv1a(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a("a"), 0xaf63_dc4c_8601_ec8c);
    }
}
