//! The one HTTP client every service goes through: rustls (aws-lc-rs, with hybrid
//! post-quantum key exchange) checked against the system's trusted certificates, an identifying User-Agent, a host allow-list enforced on every
//! request and every redirect, and a cap on how much of a response is read.
//!
//! Flatpak can't limit network access by host, so the allow-list is how the app keeps
//! to the services it names.

use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{ACCEPT, RETRY_AFTER};

/// Sent with every request, as MusicBrainz asks: the app, its version and where to find
/// the project. No personal contact details.
pub const USER_AGENT: &str = concat!(
    "TaggerTuned/",
    env!("CARGO_PKG_VERSION"),
    " ( https://github.com/1422interloper/TaggerTuned )"
);

const MAX_REDIRECTS: usize = 5;

/// The hosts the client may contact. A URL is allowed when its host is listed and it
/// uses `https`; plain `http` only for loopback hosts (local services and tests). URLs
/// carrying a user name or password are never allowed.
#[derive(Debug, Clone, Default)]
pub struct AllowList {
    hosts: Vec<String>,
    domains: Vec<String>,
}

impl AllowList {
    /// An empty list, which allows nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The services this crate talks to: MusicBrainz.
    #[must_use]
    pub fn metadata_services() -> Self {
        Self::new().host("musicbrainz.org")
    }

    /// Allow exactly `host` (an IPv6 address without brackets).
    #[must_use]
    pub fn host(mut self, host: &str) -> Self {
        self.hosts.push(host.to_ascii_lowercase());
        self
    }

    /// Allow every subdomain of `domain`, such as `ia800.us.archive.org` for
    /// `archive.org`, but not `domain` itself.
    #[must_use]
    pub fn subdomains_of(mut self, domain: &str) -> Self {
        self.domains.push(domain.to_ascii_lowercase());
        self
    }

    /// Whether a request to `url` is allowed.
    #[must_use]
    pub fn allows(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let listed = self.hosts.iter().any(|h| h == host)
            || self.domains.iter().any(|d| {
                host.len() > d.len()
                    && host.ends_with(d.as_str())
                    && host.as_bytes()[host.len() - d.len() - 1] == b'.'
            });
        let scheme = match url.scheme() {
            "https" => true,
            "http" => is_loopback(host),
            _ => false,
        };
        listed && scheme && url.username().is_empty() && url.password().is_none()
    }
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// A response read in full: its status, how long the server asked us to wait (from a
/// `Retry-After` given in seconds), and the body, decompressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// The HTTP status code.
    pub status: u16,
    /// The `Retry-After` delay, when the server sent one in seconds.
    pub retry_after: Option<Duration>,
    /// The body.
    pub body: Vec<u8>,
}

/// Why a request got no response.
#[derive(Debug)]
#[non_exhaustive]
pub enum HttpError {
    /// The URL isn't on the allow-list (or redirected somewhere that isn't).
    NotAllowed(String),
    /// The body was longer than the caller's limit, in bytes.
    TooLarge(usize),
    /// Connecting, TLS, the request itself or reading the body failed.
    Transport(reqwest::Error),
}

impl HttpError {
    /// Whether trying again later might work: a timeout or a failed connection.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transport(e) if e.is_timeout() || e.is_connect())
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAllowed(url) => write!(f, "{url} isn't on the list of allowed hosts"),
            Self::TooLarge(limit) => write!(f, "the response is larger than {limit} bytes"),
            Self::Transport(e) => {
                // reqwest keeps the useful part ("connection refused", "certificate
                // expired") in its source chain; show the whole chain on one line.
                write!(f, "{e}")?;
                let mut source = std::error::Error::source(e);
                while let Some(cause) = source {
                    write!(f, ": {cause}")?;
                    source = cause.source();
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for HttpError {}

/// The redirect target isn't on the allow-list.
#[derive(Debug)]
struct RedirectNotAllowed(String);

impl fmt::Display for RedirectNotAllowed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "redirect to {} isn't on the list of allowed hosts",
            self.0
        )
    }
}

impl std::error::Error for RedirectNotAllowed {}

/// The shared HTTP client. Cheap to clone: clones share one connection pool.
#[derive(Debug, Clone)]
pub struct Http {
    client: reqwest::Client,
    allow: Arc<AllowList>,
}

impl Http {
    /// A client limited to the hosts in `allow`.
    ///
    /// # Errors
    /// [`HttpError::Transport`] if the TLS setup fails, such as when the system's trusted
    /// certificates can't be loaded.
    pub fn new(allow: AllowList) -> Result<Self, HttpError> {
        let allow = Arc::new(allow);
        let redirects = Arc::clone(&allow);
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > MAX_REDIRECTS {
                    attempt.error("too many redirects")
                } else if redirects.allows(attempt.url()) {
                    attempt.follow()
                } else {
                    let url = attempt.url().to_string();
                    attempt.error(RedirectNotAllowed(url))
                }
            }))
            .build()
            .map_err(HttpError::Transport)?;
        Ok(Self { client, allow })
    }

    /// Whether a request to `url` would be allowed.
    #[must_use]
    pub fn allows(&self, url: &Url) -> bool {
        self.allow.allows(url)
    }

    /// GET `url`, reading at most `limit` bytes of (decompressed) body. Any status is a
    /// response; it's up to the caller what a 404 or a 503 means.
    ///
    /// # Errors
    /// [`HttpError::NotAllowed`] before anything is sent if the URL isn't allowed;
    /// [`HttpError::TooLarge`] past `limit`; otherwise [`HttpError::Transport`].
    pub async fn get(&self, url: &Url, accept: &str, limit: usize) -> Result<Response, HttpError> {
        if !self.allows(url) {
            return Err(HttpError::NotAllowed(url.to_string()));
        }
        let mut response = self
            .client
            .get(url.clone())
            .header(ACCEPT, accept)
            .send()
            .await
            .map_err(HttpError::Transport)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse().ok())
            .map(Duration::from_secs);
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(HttpError::TooLarge(limit));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(HttpError::Transport)? {
            if body.len() + chunk.len() > limit {
                return Err(HttpError::TooLarge(limit));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Response {
            status,
            retry_after,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn hosts_and_subdomains() {
        let allow = AllowList::new()
            .host("musicbrainz.org")
            .subdomains_of("archive.org");
        assert!(allow.allows(&url("https://musicbrainz.org/ws/2/release")));
        assert!(allow.allows(&url("https://MusicBrainz.org/")));
        assert!(allow.allows(&url("https://ia800.us.archive.org/x.jpg")));
        assert!(
            !allow.allows(&url("https://archive.org/")),
            "subdomains only"
        );
        assert!(!allow.allows(&url("https://evilarchive.org/")));
        assert!(!allow.allows(&url("https://musicbrainz.org.evil.example/")));
        assert!(!allow.allows(&url("https://beta.musicbrainz.org/")));
    }

    #[test]
    fn https_only_except_loopback() {
        let allow = AllowList::new()
            .host("musicbrainz.org")
            .host("127.0.0.1")
            .host("::1")
            .host("localhost");
        assert!(!allow.allows(&url("http://musicbrainz.org/")));
        assert!(!allow.allows(&url("ftp://musicbrainz.org/")));
        assert!(allow.allows(&url("http://127.0.0.1:8080/")));
        assert!(allow.allows(&url("http://[::1]:8080/")));
        assert!(allow.allows(&url("http://localhost/")));
        assert!(!allow.allows(&url("https://user:pw@musicbrainz.org/")));
        assert!(!AllowList::new().allows(&url("https://musicbrainz.org/")));
    }

    #[test]
    fn user_agent_names_the_project() {
        assert!(USER_AGENT.starts_with("TaggerTuned/0."));
        assert!(USER_AGENT.ends_with("( https://github.com/1422interloper/TaggerTuned )"));
    }
}
