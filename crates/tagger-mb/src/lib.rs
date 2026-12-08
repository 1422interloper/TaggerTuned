//! Metadata services for TaggerTuned.
//!
//! - [`Http`]: the one HTTP client: rustls with the system's trusted certificates, an
//!   identifying [`USER_AGENT`], and a host [`AllowList`] checked on every request and
//!   redirect.
//! - [`RateLimiter`]: request spacing shared by every caller of a service.
//! - [`DiskCache`]: responses kept on disk for a while, so repeat lookups are free.
//! - [`musicbrainz`]: the MusicBrainz web service client (read-only).
//!
//! Planned: the Cover Art Archive client, and release matching into `tagger-core`
//! changesets.
//!
//! Every client here is async and needs a Tokio runtime with timers enabled.

mod cache;
mod http;
mod limit;
pub mod musicbrainz;

pub use cache::DiskCache;
pub use http::{AllowList, Http, HttpError, Response, USER_AGENT};
pub use limit::RateLimiter;
