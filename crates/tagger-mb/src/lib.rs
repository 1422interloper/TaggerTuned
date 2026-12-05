//! Metadata services for the Tagger rewrite.
//!
//! Planned contents:
//! - one shared HTTP client: rustls, host allow-list, identifying User-Agent and
//!   per-service rate limits
//! - MusicBrainz web service client
//! - Cover Art Archive client
//! - AcoustID lookups, using a pure-Rust fingerprinting pipeline
//! - release matching that produces `tagger-core` changesets
