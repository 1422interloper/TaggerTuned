//! The MusicBrainz client against a scripted local server: what it sends, rate limiting,
//! retries, caching, and refusing what it shouldn't fetch.

mod common;

use std::time::Duration;

use common::{MockServer, Reply, TempDir, fixture};
use tagger_core::Mbid;
use tagger_mb::musicbrainz::{self, MusicBrainz, ReleaseQuery, Retry};
use tagger_mb::{AllowList, DiskCache, Http, HttpError, USER_AGENT};

const RELEASE: &str = "83ff6988-2f79-40b9-82d5-437f2a5da5f3";

fn release_id() -> Mbid {
    RELEASE.parse().unwrap()
}

/// A client for `server`: loopback allowed, short interval and retry delays.
fn client(server: &MockServer, interval: Duration) -> musicbrainz::Builder {
    let http = Http::new(AllowList::new().host("127.0.0.1")).unwrap();
    MusicBrainz::builder(http)
        .base_url(&server.base)
        .interval(interval)
        .retry(Retry {
            attempts: 3,
            first_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(100),
        })
}

#[tokio::test]
async fn lookup_sends_a_polite_request_and_is_cached() {
    let server = MockServer::start(vec![Reply::new(200, fixture("release-lookup.json"))]);
    let cache_dir = TempDir::new("lookup-cache");
    let cache = DiskCache::open(&cache_dir.0, Duration::from_secs(60)).unwrap();
    let mb = client(&server, Duration::from_millis(10))
        .cache(cache)
        .build();

    let release = mb.release(&release_id()).await.unwrap();
    assert_eq!(release.title, "Back in Black");
    assert_eq!(release.media[0].tracks.len(), 10);

    let seen = server.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].target,
        format!(
            "/ws/2/release/{RELEASE}?inc=recordings+artist-credits+release-groups+labels+media+isrcs&fmt=json"
        )
    );
    assert_eq!(seen[0].header("user-agent"), Some(USER_AGENT));
    assert_eq!(seen[0].header("accept"), Some("application/json"));
    assert!(
        seen[0]
            .header("accept-encoding")
            .is_some_and(|v| v.contains("gzip"))
    );

    // The server is gone now: the second lookup must come from the cache.
    let again = mb.clone().release(&release_id()).await.unwrap();
    assert_eq!(again, release);
    assert_eq!(server.seen().len(), 1);
}

#[tokio::test]
async fn busy_responses_are_retried_within_the_rate_limit() {
    let interval = Duration::from_millis(150);
    let server = MockServer::start(vec![
        Reply::new(503, fixture("busy.json")),
        Reply::new(503, fixture("busy.json")).header("Retry-After", "0"),
        Reply::new(200, fixture("release-search.json")),
    ]);
    let mb = client(&server, interval).build();
    let query = ReleaseQuery {
        title: Some("Back in Black".into()),
        artist: Some("AC/DC".into()),
        ..ReleaseQuery::default()
    };
    let search = mb.search_releases(&query, 3, 0).await.unwrap();
    assert_eq!(search.releases[0].score, Some(100));

    let seen = server.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[0].target,
        "/ws/2/release?query=release%3A%28back+in+black%29+AND+artist%3A%28ac%5C%2Fdc%29&limit=3&offset=0&fmt=json"
    );
    for pair in seen.windows(2) {
        let gap = pair[1].at.duration_since(pair[0].at);
        // The server stamps the time it accepts each connection, a little after the
        // client's slot; allow a few milliseconds of scheduling noise.
        assert!(gap + Duration::from_millis(5) >= interval, "{gap:?}");
    }
}

#[tokio::test]
async fn giving_up_reports_busy_with_the_servers_message() {
    let server = MockServer::start(vec![
        Reply::new(503, fixture("busy.json")),
        Reply::new(503, fixture("busy.json")),
        Reply::new(503, fixture("busy.json")),
    ]);
    let mb = client(&server, Duration::from_millis(1)).build();
    let error = mb.release(&release_id()).await.unwrap_err();
    assert!(error.is_busy());
    assert_eq!(
        error.to_string(),
        "MusicBrainz answered with HTTP 503: The MusicBrainz web server is currently busy. \
         Please try again later."
    );
    assert_eq!(server.seen().len(), 3, "three attempts, then stop");
}

#[tokio::test]
async fn not_found_and_bad_requests_are_not_retried() {
    let server = MockServer::start(vec![
        Reply::new(404, r#"{"error": "Not Found"}"#),
        Reply::new(400, r#"{"error": "Invalid inc parameter"}"#),
    ]);
    let mb = client(&server, Duration::from_millis(1)).build();
    assert!(matches!(
        mb.release(&release_id()).await,
        Err(musicbrainz::Error::NotFound)
    ));
    let error = mb.artist(&release_id()).await.unwrap_err();
    assert!(
        matches!(&error, musicbrainz::Error::Status { status: 400, message: Some(m) } if m == "Invalid inc parameter"),
        "{error:?}"
    );
    assert_eq!(server.seen().len(), 2);
}

#[tokio::test]
async fn hosts_off_the_list_are_never_contacted() {
    let server = MockServer::start(vec![Reply::new(200, "{}")]);
    let http = Http::new(AllowList::metadata_services()).unwrap();
    let mb = MusicBrainz::builder(http).base_url(&server.base).build();
    let error = mb.release(&release_id()).await.unwrap_err();
    assert!(
        matches!(error, musicbrainz::Error::Http(HttpError::NotAllowed(_))),
        "{error:?}"
    );
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn redirects_off_the_list_are_refused() {
    let server = MockServer::start(vec![
        Reply::new(302, "").header("Location", "https://evil.example/ws/2/release"),
    ]);
    let mb = client(&server, Duration::from_millis(1)).build();
    let error = mb.release(&release_id()).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("evil.example/ws/2/release isn't on the list"),
        "{error}"
    );
}

#[tokio::test]
async fn oversized_and_malformed_responses_fail_cleanly() {
    let server = MockServer::start(vec![
        Reply::new(200, vec![b' '; (16 << 20) + 1]),
        Reply::new(200, r#"{"id": "not-an-mbid", "title": "x"}"#),
    ]);
    let mb = client(&server, Duration::from_millis(1)).build();
    let error = mb.release(&release_id()).await.unwrap_err();
    assert!(
        matches!(error, musicbrainz::Error::Http(HttpError::TooLarge(_))),
        "{error:?}"
    );
    let error = mb.release(&release_id()).await.unwrap_err();
    assert!(matches!(error, musicbrainz::Error::Decode(_)), "{error:?}");
}

#[tokio::test]
async fn empty_searches_send_nothing() {
    let server = MockServer::start(vec![]);
    let mb = client(&server, Duration::from_millis(1)).build();
    let error = mb
        .search_releases(&ReleaseQuery::default(), 10, 0)
        .await
        .unwrap_err();
    assert!(matches!(error, musicbrainz::Error::EmptyQuery));
}

/// Against the real musicbrainz.org: `cargo test -p tagger-mb -- --ignored`. One search
/// and one lookup, within the rate limit.
#[tokio::test]
#[ignore = "uses the network"]
async fn live_musicbrainz() {
    let mb = MusicBrainz::builder(Http::new(AllowList::metadata_services()).unwrap()).build();
    let query = ReleaseQuery {
        title: Some("Back in Black".into()),
        artist: Some("AC/DC".into()),
        tracks: Some(10),
        ..ReleaseQuery::default()
    };
    let search = mb.search_releases(&query, 5, 0).await.unwrap();
    assert!(search.count > 0);
    assert!(
        search
            .releases
            .iter()
            .all(|r| r.title.eq_ignore_ascii_case("back in black"))
    );
    let release = mb.release(&release_id()).await.unwrap();
    assert_eq!(release.artist_credit.display(), "AC/DC");
}
