//! Metadata services for TaggerTuned.
//!
//! - [`Http`]: the one HTTP client: rustls with the system's trusted certificates, an
//!   identifying [`USER_AGENT`], and a host [`AllowList`] checked on every request and
//!   redirect.
//! - [`RateLimiter`]: request spacing shared by every caller of a service.
//! - [`DiskCache`]: responses kept on disk for a while, so repeat lookups are free.
//! - [`musicbrainz`]: the MusicBrainz web service client (read-only).
//! - [`matching`]: pairing an album's files with a MusicBrainz release and proposing its
//!   tags as a `tagger-core` changeset (pure: no network, no disk).
//!
//! Planned: the Cover Art Archive client.
//!
//! Every client here is async and needs a Tokio runtime with timers enabled.

mod cache;
mod http;
mod limit;
pub mod matching;
pub mod musicbrainz;

pub use cache::DiskCache;
pub use http::{AllowList, Http, HttpError, Response, USER_AGENT};
pub use limit::RateLimiter;
