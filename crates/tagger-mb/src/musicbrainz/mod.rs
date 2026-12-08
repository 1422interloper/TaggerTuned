//! A read-only client for the MusicBrainz web service (WS/2, JSON).
//!
//! It keeps to MusicBrainz's rules for clients: at most one request per second from the
//! whole app (every clone of a [`MusicBrainz`] shares one [`RateLimiter`]), an
//! identifying User-Agent, and backing off when the server is busy. A 503 there is
//! routine, MusicBrainz's way of saying "slow down", so busy responses are retried with
//! exponential backoff and jitter. Successful responses can be kept in a [`DiskCache`],
//! so a second pass over a library costs no requests.
//!
//! No account or API key is needed: v1 only looks data up.

mod query;
mod types;

use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::BuildHasher;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use serde::de::DeserializeOwned;
use tagger_core::Mbid;

pub use query::{ReleaseQuery, escape};
pub use types::{
    Artist, ArtistCredit, CreditedArtist, Label, LabelInfo, Medium, Recording, Release,
    ReleaseGroup, ReleaseSearch, TextRepresentation, Track,
};

use crate::cache::DiskCache;
use crate::http::{Http, HttpError};
use crate::limit::RateLimiter;

/// The public MusicBrainz web service.
pub const BASE_URL: &str = "https://musicbrainz.org/ws/2/";

/// What a release lookup includes: tracks with their recordings and ISRCs, artist
/// credits throughout, the release group and labels. Everything Picard's standard tags
/// need. Space-separated here; form encoding sends it `+`-joined, as MusicBrainz documents.
pub const RELEASE_INC: &str = "recordings artist-credits release-groups labels media isrcs";

/// Responses larger than this are refused. The biggest box sets come to a few MB.
const MAX_RESPONSE: usize = 16 << 20;

/// Why a request gave no result.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The request couldn't be made, or no response came.
    Http(HttpError),
    /// MusicBrainz has no such entity.
    NotFound,
    /// Any other unsuccessful response, after retries for busy ones, with the message
    /// MusicBrainz gave, if any.
    Status {
        /// The HTTP status code.
        status: u16,
        /// MusicBrainz's explanation.
        message: Option<String>,
    },
    /// The response wasn't the JSON expected.
    Decode(serde_json::Error),
    /// A search with nothing to search for.
    EmptyQuery,
}

impl Error {
    /// Whether MusicBrainz was too busy to answer, even after retrying.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Status { status, .. } if is_busy(*status))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(e) => write!(f, "couldn't reach MusicBrainz: {e}"),
            Self::NotFound => f.write_str("MusicBrainz has no such entry"),
            Self::Status { status, message } => {
                write!(f, "MusicBrainz answered with HTTP {status}")?;
                if let Some(message) = message {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::Decode(e) => write!(f, "MusicBrainz sent an unexpected response: {e}"),
            Self::EmptyQuery => f.write_str("the search has nothing to search for"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(e) => Some(e),
            Self::Decode(e) => Some(e),
            _ => None,
        }
    }
}

/// How busy responses and dropped connections are retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// Tries in all, the first included. At least 1.
    pub attempts: u32,
    /// The wait before the first retry; it doubles each time after.
    pub first_delay: Duration,
    /// The longest wait, including one the server asks for with `Retry-After`.
    pub max_delay: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            attempts: 5,
            first_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl Retry {
    /// The wait before retry number `retry` (from 1): exponential, capped, and jittered
    /// down to as little as half, so clients that failed together don't retry together.
    fn delay(&self, retry: u32, random: u64) -> Duration {
        let exponential = self
            .first_delay
            .saturating_mul(1_u32 << retry.saturating_sub(1).min(16))
            .min(self.max_delay);
        let half = exponential / 2;
        let span = u64::try_from(half.as_millis()).unwrap_or(u64::MAX);
        half + Duration::from_millis(random % span.saturating_add(1))
    }
}

/// Builds a [`MusicBrainz`] client.
#[derive(Debug)]
pub struct Builder {
    http: Http,
    base: Url,
    interval: Duration,
    cache: Option<DiskCache>,
    retry: Retry,
}

impl Builder {
    /// Talk to another server with the same API, such as a mirror or a test server. Its
    /// host must be on the [`Http`] client's allow-list.
    ///
    /// # Panics
    /// If `url` isn't an absolute URL.
    #[must_use]
    pub fn base_url(mut self, url: &str) -> Self {
        let mut base = Url::parse(url).expect("an absolute base URL");
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        self.base = base;
        self
    }

    /// The least time between requests. One second for musicbrainz.org; a private
    /// mirror may allow more.
    #[must_use]
    pub fn interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Keep successful responses in `cache`.
    #[must_use]
    pub fn cache(mut self, cache: DiskCache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// How to retry busy responses.
    #[must_use]
    pub fn retry(mut self, retry: Retry) -> Self {
        self.retry = Retry {
            attempts: retry.attempts.max(1),
            ..retry
        };
        self
    }

    /// The client.
    #[must_use]
    pub fn build(self) -> MusicBrainz {
        MusicBrainz {
            inner: Arc::new(Inner {
                http: self.http,
                base: self.base,
                limiter: RateLimiter::new(self.interval),
                cache: self.cache,
                retry: self.retry,
                random: RandomState::new(),
            }),
        }
    }
}

/// The MusicBrainz client. Clones share one rate limit, cache and connection pool, so
/// hand clones to everything that looks data up.
#[derive(Debug, Clone)]
pub struct MusicBrainz {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    http: Http,
    base: Url,
    limiter: RateLimiter,
    cache: Option<DiskCache>,
    retry: Retry,
    /// Seeded randomly per client: the jitter source, with no random-number crate.
    random: RandomState,
}

impl MusicBrainz {
    /// A client for musicbrainz.org through `http`, one request per second, with default
    /// retries and no cache.
    ///
    /// # Panics
    /// Never: [`BASE_URL`] is a valid URL.
    #[must_use]
    pub fn builder(http: Http) -> Builder {
        Builder {
            http,
            base: Url::parse(BASE_URL).expect("BASE_URL is valid"),
            interval: Duration::from_secs(1),
            cache: None,
            retry: Retry::default(),
        }
    }

    /// Search for releases, best match first: at most `limit` (1 to 100) from `offset`.
    ///
    /// # Errors
    /// [`Error::EmptyQuery`] if the query has nothing to search for; otherwise as
    /// [`Error`] describes.
    pub async fn search_releases(
        &self,
        query: &ReleaseQuery,
        limit: u8,
        offset: u32,
    ) -> Result<ReleaseSearch, Error> {
        let query = query.to_string();
        if query.is_empty() {
            return Err(Error::EmptyQuery);
        }
        let limit = limit.clamp(1, 100).to_string();
        let offset = offset.to_string();
        let url = self.url(
            "release",
            &[("query", &query), ("limit", &limit), ("offset", &offset)],
        );
        self.get_json(url).await
    }

    /// Look a release up, with tracks, artist credits, release group and labels
    /// ([`RELEASE_INC`]).
    ///
    /// # Errors
    /// [`Error::NotFound`] if there's no such release; otherwise as [`Error`] describes.
    pub async fn release(&self, id: &Mbid) -> Result<Release, Error> {
        let url = self.url(&format!("release/{id}"), &[("inc", RELEASE_INC)]);
        self.get_json(url).await
    }

    /// Look a recording up, with its artist credits and ISRCs.
    ///
    /// # Errors
    /// [`Error::NotFound`] if there's no such recording; otherwise as [`Error`]
    /// describes.
    pub async fn recording(&self, id: &Mbid) -> Result<Recording, Error> {
        let url = self.url(
            &format!("recording/{id}"),
            &[("inc", "artist-credits isrcs")],
        );
        self.get_json(url).await
    }

    /// Look an artist up.
    ///
    /// # Errors
    /// [`Error::NotFound`] if there's no such artist; otherwise as [`Error`] describes.
    pub async fn artist(&self, id: &Mbid) -> Result<Artist, Error> {
        let url = self.url(&format!("artist/{id}"), &[]);
        self.get_json(url).await
    }

    fn url(&self, path: &str, params: &[(&str, &str)]) -> Url {
        // `path` is an entity name, maybe with an MBID: nothing that could leave the base.
        let mut url = self.inner.base.join(path).expect("a relative entity path");
        url.query_pairs_mut()
            .extend_pairs(params)
            .append_pair("fmt", "json");
        url
    }

    async fn get_json<T: DeserializeOwned>(&self, url: Url) -> Result<T, Error> {
        let cache = self.inner.cache.as_ref();
        if let Some(body) = cache.and_then(|c| c.get(url.as_str()))
            && let Ok(value) = serde_json::from_slice(&body)
        {
            return Ok(value);
        }
        let body = self.fetch(&url).await?;
        let value = serde_json::from_slice(&body).map_err(Error::Decode)?;
        if let Some(cache) = cache {
            // Best-effort: a full disk shouldn't fail the lookup.
            let _ = cache.put(url.as_str(), &body);
        }
        Ok(value)
    }

    /// GET `url` within the rate limit, retrying busy responses and dropped connections.
    async fn fetch(&self, url: &Url) -> Result<Vec<u8>, Error> {
        let inner = &self.inner;
        let mut tries = 0;
        loop {
            inner.limiter.wait().await;
            tries += 1;
            let (error, asked) = match inner.http.get(url, "application/json", MAX_RESPONSE).await {
                Ok(response) if response.status == 200 => return Ok(response.body),
                Ok(response) if response.status == 404 => return Err(Error::NotFound),
                Ok(response) => {
                    let error = Error::Status {
                        status: response.status,
                        message: error_message(&response.body),
                    };
                    if !is_busy(response.status) {
                        return Err(error);
                    }
                    (error, response.retry_after)
                }
                Err(e) if e.is_transient() => (Error::Http(e), None),
                Err(e) => return Err(Error::Http(e)),
            };
            if tries >= inner.retry.attempts {
                return Err(error);
            }
            let random = inner.random.hash_one((url.as_str(), tries));
            let wait = asked
                .unwrap_or_else(|| inner.retry.delay(tries, random))
                .min(inner.retry.max_delay);
            tokio::time::sleep(wait).await;
        }
    }
}

/// Statuses that mean "try again later": rate limited, or the server or a proxy in front
/// of it is overloaded.
fn is_busy(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// MusicBrainz's `{"error": "..."}` message, if the body is one.
fn error_message(body: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Body {
        error: String,
    }
    serde_json::from_slice::<Body>(body)
        .ok()
        .map(|b| b.error)
        .filter(|m| !m.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_with_jitter_and_a_cap() {
        let retry = Retry {
            attempts: 5,
            first_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(5),
        };
        let bounds = |n| {
            let lowest = retry.delay(n, 0);
            let highest = (0..200).map(|r| retry.delay(n, r * 7919)).max().unwrap();
            (lowest, highest)
        };
        assert_eq!(bounds(1).0, Duration::from_millis(500));
        assert!(bounds(1).1 <= Duration::from_secs(1));
        assert_eq!(bounds(2).0, Duration::from_secs(1));
        assert!(bounds(2).1 <= Duration::from_secs(2));
        assert_eq!(
            bounds(10).0,
            Duration::from_millis(2500),
            "capped at 5s, jittered"
        );
        assert!(bounds(10).1 <= Duration::from_secs(5));
        assert_eq!(
            retry.delay(u32::MAX, u64::MAX),
            retry.delay(u32::MAX, u64::MAX)
        );
    }

    #[test]
    fn urls_carry_the_query_and_format() {
        let http = Http::new(crate::AllowList::metadata_services()).unwrap();
        let mb = MusicBrainz::builder(http).build();
        let id: Mbid = "83ff6988-2f79-40b9-82d5-437f2a5da5f3".parse().unwrap();
        let url = mb.url(&format!("release/{id}"), &[("inc", RELEASE_INC)]);
        assert_eq!(
            url.as_str(),
            "https://musicbrainz.org/ws/2/release/83ff6988-2f79-40b9-82d5-437f2a5da5f3\
             ?inc=recordings+artist-credits+release-groups+labels+media+isrcs&fmt=json"
        );
    }

    #[test]
    fn error_messages() {
        assert_eq!(
            error_message(br#"{"error": "Invalid mbid.", "help": "..."}"#).as_deref(),
            Some("Invalid mbid.")
        );
        assert_eq!(error_message(b"<html>busy</html>"), None);
    }
}
