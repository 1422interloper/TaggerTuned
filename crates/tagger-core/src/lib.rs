//! Core library for the Tagger rewrite.
//!
//! This crate owns the canonical tag model (aligned with Navidrome's tag mappings),
//! reading and writing tags, library scanning, the Navidrome conformance linter, and
//! changesets. A changeset is the only path that writes to disk.
//!
//! It deliberately has no GUI and no network dependencies, so it builds and tests on
//! any host.

/// Version of the core library, taken from the workspace version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_set() {
        assert!(!VERSION.is_empty());
    }
}
