//! Opt-in online lookups. Nothing here runs unless the user switched the matching feature on; the callers check.
//!
//! What leaves the computer: MusicBrainz gets artist and album, Cover Art Archive a release id, LRCLIB artist, title,
//! album and duration. No file paths, server names or credentials.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const USER_AGENT: &str = concat!(
    "ShellbeatDesktop/",
    env!("CARGO_PKG_VERSION"),
    " ( ",
    env!("CARGO_PKG_REPOSITORY"),
    " )"
);

const MUSICBRAINZ_INTERVAL: Duration = Duration::from_millis(1100);
const COVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const COVER_LOOKUP_BUDGET: Duration = Duration::from_secs(15);
const MAX_COVER_RESPONSE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct HttpResponse {
    /// 0 when there was no complete answer: not https, network trouble, timeout or a too large body.
    pub status: u16,
    /// Filled only for status 200.
    pub body: Vec<u8>,
}

/// Blocking HTTPS GET with redirects, a bounded size and a timeout for the whole request.
pub fn https_get(url: &str, timeout: Duration, max_bytes: u64) -> HttpResponse {
    let request = || -> Result<HttpResponse, ureq::Error> {
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .user_agent(USER_AGENT)
            .accept("application/json, image/*, */*")
            .build()
            .new_agent();
        let mut response = agent.get(url).call()?;
        let status = response.status().as_u16();
        let body = match status {
            200 => response
                .body_mut()
                .with_config()
                .limit(max_bytes)
                .read_to_vec()?,
            _ => Vec::new(),
        };
        Ok(HttpResponse { status, body })
    };
    request().unwrap_or_default()
}

/// `base?name=value&...` with everything but unreserved characters escaped.
pub(crate) fn url_with_query(base: &str, items: &[(&str, &str)]) -> String {
    let mut url = base.to_owned();
    for (i, (name, value)) in items.iter().enumerate() {
        url.push(if i == 0 { '?' } else { '&' });
        url.push_str(name);
        url.push('=');
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    url.push(byte.into())
                }
                _ => url.push_str(&format!("%{byte:02X}")),
            }
        }
    }
    url
}

/// MusicBrainz release search for an album.
pub fn music_brainz_search_url(artist: &str, album: &str) -> String {
    let quote = |text: &str| text.replace('\\', "\\\\").replace('"', "\\\"");
    let query = format!(
        "release:\"{}\" AND artist:\"{}\"",
        quote(album),
        quote(artist)
    );
    url_with_query(
        "https://musicbrainz.org/ws/2/release/",
        &[("query", &query), ("fmt", "json"), ("limit", "5")],
    )
}

fn well_formed_id(id: &str) -> bool {
    crate::settings::is_valid_id(&id.to_ascii_lowercase())
}

/// Ids of the best matches (score at least 80), at most `max_ids`.
pub fn parse_music_brainz_release_ids(json: &[u8], max_ids: usize) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let answer: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    for release in answer["releases"].as_array().into_iter().flatten() {
        if ids.len() >= max_ids {
            break;
        }
        let id = release["id"].as_str().unwrap_or_default();
        let score = release["score"].as_f64().unwrap_or(100.0);
        if score >= 80.0 && well_formed_id(id) && !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
    }
    ids
}

/// `None` for a malformed id.
pub fn cover_art_front_url(release_id: &str) -> Option<String> {
    well_formed_id(release_id)
        .then(|| format!("https://coverartarchive.org/release/{release_id}/front-250"))
}

#[derive(Debug, Clone, PartialEq)]
pub enum CoverLookup {
    Found(Vec<u8>),
    /// The services answered and have no cover.
    NotFound,
    /// Network trouble, a server error or not enough to search with.
    NoAnswer,
}

/// Reserves the next MusicBrainz request slot (at most one per second in this process) and returns the wait for it.
fn reserve_music_brainz_slot() -> Duration {
    static NEXT_SLOT: Mutex<Option<Instant>> = Mutex::new(None);
    let mut next = NEXT_SLOT.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let slot = next.map_or(now, |next| next.max(now));
    *next = Some(slot + MUSICBRAINZ_INTERVAL);
    slot - now
}

/// Front cover image bytes for an album. Asks MusicBrainz, then Cover Art Archive for up to three releases; gives up
/// after about 15 seconds.
pub fn fetch_online_cover(artist: &str, album: &str) -> CoverLookup {
    if artist.trim().is_empty() || album.trim().is_empty() {
        return CoverLookup::NoAnswer;
    }
    let deadline = Instant::now() + COVER_LOOKUP_BUDGET;
    let wait = reserve_music_brainz_slot();
    if wait >= COVER_LOOKUP_BUDGET {
        return CoverLookup::NoAnswer;
    }
    std::thread::sleep(wait);
    find_cover(artist, album, &|url| {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return HttpResponse::default();
        }
        https_get(url, left.min(COVER_REQUEST_TIMEOUT), MAX_COVER_RESPONSE)
    })
}

fn find_cover(artist: &str, album: &str, get: &dyn Fn(&str) -> HttpResponse) -> CoverLookup {
    let search = get(&music_brainz_search_url(artist, album));
    if search.status != 200 {
        return CoverLookup::NoAnswer;
    }
    let mut result = CoverLookup::NotFound;
    for url in parse_music_brainz_release_ids(&search.body, 3)
        .iter()
        .filter_map(|id| cover_art_front_url(id))
    {
        let image = get(&url);
        if !image.body.is_empty() {
            return CoverLookup::Found(image.body);
        }
        if image.status != 404 {
            result = CoverLookup::NoAnswer;
        }
    }
    result
}

/// Songsterr search page for "artist title", opened in the browser.
pub fn songsterr_url(query: &str, bass: bool) -> String {
    let query = format!("{query} {}", if bass { "bass" } else { "guitar" });
    url_with_query("https://www.songsterr.com/", &[("pattern", query.trim())])
}

/// Whether the marker file of a failed lookup exists and is younger than `max_age`.
pub(crate) fn is_recent_miss(marker: &Path, max_age: Duration) -> bool {
    std::fs::metadata(marker)
        .and_then(|m| m.modified())
        // A time in the future (the clock was set back) counts as recent.
        .is_ok_and(|time| time.elapsed().unwrap_or_default() < max_age)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn music_brainz_urls_and_answers() {
        assert_eq!(
            music_brainz_search_url("The \"Band\"", "Alb\\um"),
            "https://musicbrainz.org/ws/2/release/?query=release%3A%22Alb%5C%5Cum%22%20AND%20artist%3A%22The%20%5C%22Band%5C%22%22&fmt=json&limit=5"
        );
        let plus = music_brainz_search_url("Me + You", "X+Y");
        assert!(!plus.contains('+') && plus.contains("%2B"));

        let json = br#"{"created":"2024-01-01T00:00:00Z","count":4,"releases":[
            {"id":"11111111-2222-3333-4444-555555555555","score":100,"title":"A"},
            {"id":"not-an-id","score":100},
            {"id":"11111111-2222-3333-4444-555555555555","score":99},
            {"id":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee","score":50},
            {"id":"AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEF","score":90},
            {"id":"bbbbbbbb-bbbb-cccc-dddd-eeeeeeeeeeee","score":85}]}"#;
        assert_eq!(
            parse_music_brainz_release_ids(json, 2),
            [ID, "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEF"]
        );
        assert_eq!(parse_music_brainz_release_ids(json, 10).len(), 3);
        for bad in [&b""[..], b"{\"releases\":5}", b"[]", b"{\"releases\":[5]}"] {
            assert!(parse_music_brainz_release_ids(bad, 3).is_empty());
        }
        assert_eq!(
            cover_art_front_url(ID).unwrap(),
            format!("https://coverartarchive.org/release/{ID}/front-250")
        );
        assert_eq!(cover_art_front_url("../../x"), None);
    }

    #[test]
    fn user_agent_names_the_project_only() {
        assert!(USER_AGENT.starts_with("ShellbeatDesktop/"));
        assert!(USER_AGENT.ends_with("( https://github.com/jussirantala/shellbeat-desktop )"));
        assert!(!USER_AGENT.contains('@'));
    }

    #[test]
    fn songsterr_search() {
        assert_eq!(
            songsterr_url("A & B Song", false),
            "https://www.songsterr.com/?pattern=A%20%26%20B%20Song%20guitar"
        );
        assert!(songsterr_url("", true).ends_with("?pattern=bass"));
    }

    #[test]
    fn plain_http_is_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let answer = https_get(&url, Duration::from_secs(2), 100);
        assert_eq!(answer, HttpResponse::default());
        assert!(listener.accept().is_err(), "a connection was made");
    }

    #[test]
    fn a_silent_server_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/", listener.local_addr().unwrap());
        let start = Instant::now();
        let answer = https_get(&url, Duration::from_millis(300), 100);
        assert_eq!(answer, HttpResponse::default());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn requests_are_spaced_out() {
        let first = reserve_music_brainz_slot();
        assert!(reserve_music_brainz_slot() > first);
    }

    #[test]
    fn cover_lookup_outcomes() {
        let lookup = |search: u16, cover: u16| {
            find_cover("Artist", "Album", &|url| {
                if url.starts_with("https://musicbrainz.org/") {
                    let body = format!(r#"{{"releases":[{{"id":"{ID}"}}]}}"#).into_bytes();
                    HttpResponse {
                        status: search,
                        body,
                    }
                } else {
                    let body = if cover == 200 { vec![1] } else { vec![] };
                    HttpResponse {
                        status: cover,
                        body,
                    }
                }
            })
        };
        assert_eq!(lookup(200, 200), CoverLookup::Found(vec![1]));
        assert_eq!(lookup(200, 404), CoverLookup::NotFound);
        assert_eq!(lookup(200, 503), CoverLookup::NoAnswer);
        assert_eq!(lookup(200, 0), CoverLookup::NoAnswer);
        assert_eq!(lookup(503, 200), CoverLookup::NoAnswer);
        assert_eq!(fetch_online_cover(" ", "Album"), CoverLookup::NoAnswer);
    }

    #[test]
    fn miss_markers_expire() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("x.miss");
        let day = Duration::from_secs(24 * 3600);
        assert!(!is_recent_miss(&marker, day));
        let file = std::fs::File::create(&marker).unwrap();
        assert!(is_recent_miss(&marker, day));
        file.set_modified(std::time::SystemTime::now() - 2 * day)
            .unwrap();
        assert!(!is_recent_miss(&marker, day));
    }
}
