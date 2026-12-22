//! The `Source` trait and the list of sources.

pub mod applemusic;
pub mod deezer;
pub mod http;
pub mod soundcloud;
pub mod spotify;
pub mod tidal;
pub mod youtube;
pub mod ytdlp;

use std::{
    collections::HashMap,
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::track::{Track, TrackInfo};

/// Background resolves at once. Beyond that we skip them, they only save time.
pub const AHEAD_LIMIT: usize = 8;

/// A match this close in length counts as the same recording.
pub const MIRROR_SLACK_MS: u64 = 15_000;
pub const MIRROR_CACHE_LIMIT: usize = 5000;
/// A music video with an intro is still the song, a ten hour loop isn't.
const VIDEO_SLACK_MS: u64 = 60_000;
/// In a title or channel name, these mean it's not the original recording.
const OTHER_VERSIONS: [&str; 24] = [
    "karaoke",
    "instrumental",
    "originally performed",
    "in the style of",
    "made famous by",
    "tribute",
    "cover",
    "covers",
    "parody",
    "remix",
    "mashup",
    "sped up",
    "speed up",
    "slowed",
    "reverb",
    "nightcore",
    "8d",
    "bass boosted",
    "low quality",
    "clean",
    "live",
    "acoustic",
    "reaction",
    "kidz bop",
];
/// How many matches to try when YouTube won't play one, e.g. because of an age limit.
const MATCHES_TRIED: usize = 3;
/// How many results of each search to look at.
const MATCHES_COMPARED: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Severity {
    /// Expected: private video, dead link.
    Common,
    /// Something on the remote side may have changed.
    Suspicious,
    /// Our bug.
    Fault,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Common => "common",
            Severity::Suspicious => "suspicious",
            Severity::Fault => "fault",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub message: String,
    pub severity: Severity,
    pub cause: String,
}

impl Failure {
    pub fn new(severity: Severity, message: impl Into<String>, cause: impl Into<String>) -> Failure {
        Failure { message: message.into(), severity, cause: cause.into() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LoadResult {
    Track(Track),
    /// `selected` is the linked track, or -1.
    Playlist {
        name: String,
        selected: i32,
        tracks: Vec<Track>,
        /// Lavalink's `pluginInfo`, `{}` if empty.
        plugin_info: serde_json::Value,
    },
    Search(Vec<Track>),
    Empty,
    Error(Failure),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// Needed for range requests.
    pub length: Option<u64>,
    pub expires_at: Instant,
    /// The URL came from a user, so only allow public addresses.
    pub public_only: bool,
}

pub const NOT_PUBLIC: &str = "not an address on the public internet";

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            let special = ip.is_unspecified() || ip.is_loopback() || ip.is_private() || ip.is_link_local();
            let special = special || ip.is_broadcast() || ip.is_multicast() || ip.is_documentation();
            // this network, CGNAT, protocol assignments, benchmarking, reserved
            let set_aside = a == 0 || (a == 100 && (64..128).contains(&b)) || (a == 192 && b == 0 && c == 0);
            !(special || set_aside || (a == 198 && (b == 18 || b == 19)) || a >= 240)
        }
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(inside) => is_public(IpAddr::V4(inside)),
            None => {
                let [first, second, ..] = ip.segments();
                // Only 2000::/3 is handed out. Within it: protocol assignments with Teredo, documentation
                // twice, and 6to4. Teredo and 6to4 can lead to an IPv4 address.
                let set_aside = (first == 0x2001 && (second < 0x200 || second == 0xdb8)) || first == 0x2002;
                first & 0xe000 == 0x2000 && !set_aside && !(first == 0x3fff && second < 0x1000)
            }
        },
    }
}

/// This machine's own addresses are public too, but reaching it that way would get past its firewall.
/// Only an address of ours can be bound.
fn is_ours(ip: IpAddr) -> bool {
    std::net::UdpSocket::bind((ip, 0)).is_ok()
}

fn may_fetch(ip: IpAddr) -> bool {
    is_public(ip) && !is_ours(ip)
}

/// Only catches literal private addresses. Host names are checked on lookup by `public_client`.
pub fn names_public_host(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str().filter(|_| matches!(url.scheme(), "http" | "https")) else { return false };
    host.trim_matches(['[', ']']).parse().map_or(true, may_fetch)
}

/// DNS resolver that drops private addresses.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = found.filter(|address| may_fetch(address.ip())).collect();
            if public.is_empty() {
                return Err(NOT_PUBLIC.into());
            }
            Ok(Box::new(public.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// HTTP client for user links. Can't reach private addresses, not through DNS or redirects either.
/// Never fall back to a normal client if this is `None`.
pub fn public_client() -> Option<reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    let build = || {
        let redirects = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if names_public_host(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error(NOT_PUBLIC)
            }
        });
        // plenty of hosts reject requests without a user agent
        let name = concat!("jade/", env!("CARGO_PKG_VERSION"));
        let builder = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).redirect(redirects);
        let builder = builder.user_agent(name);
        builder.dns_resolver(Arc::new(PublicOnly)).no_proxy().build().ok()
    };
    CLIENT.get_or_init(build).clone()
}

pub fn client_for(stream: &Stream) -> Result<reqwest::Client, String> {
    if !stream.public_only {
        return Ok(media_client());
    }
    if !reqwest::Url::parse(&stream.url).is_ok_and(|url| names_public_host(&url)) {
        return Err(NOT_PUBLIC.to_string());
    }
    public_client().ok_or_else(|| "jade could not set up its guarded HTTP client".to_string())
}

/// Shared, so a source that checks a stream first leaves the connection open for the deck.
pub fn media_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    // no overall timeout, a stream stays open as long as the track plays
    let build = || reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build().unwrap_or_default();
    CLIENT.get_or_init(build).clone()
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Source: Send + Sync {
    fn name(&self) -> &'static str;
    /// `None` if the identifier isn't ours.
    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>>;
    fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>>;
    /// For when the last URL was refused while playing.
    fn stream_again<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        self.stream(info)
    }
    /// True if we only have metadata and the audio comes from YouTube.
    fn mirrored(&self, _: &TrackInfo) -> bool {
        false
    }
    /// Clears expired cache entries. Called every minute.
    fn tidy(&self) {}
}

/// Lowercase words with a space around each, so that "live" isn't found in "Olive".
fn words(name: &str) -> String {
    let name = name.to_lowercase().replace(['\'', '’'], "");
    let words: Vec<_> = name.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).collect();
    format!(" {} ", words.join(" "))
}

/// The part before any of `ends`, or everything when nothing is before them.
fn before<'a>(name: &'a str, ends: &[&str]) -> &'a str {
    let end = ends.iter().filter_map(|end| name.find(end)).min().unwrap_or(name.len());
    if words(&name[..end]).trim().is_empty() { name } else { &name[..end] }
}

/// How well a search result fits the track. 0 is the song itself, higher is worse.
fn misfit(wanted: &TrackInfo, found: &TrackInfo) -> u8 {
    let (asked, result) =
        (words(&format!("{} {}", wanted.title, wanted.author)), words(&format!("{} {}", found.title, found.author)));
    let other = OTHER_VERSIONS.iter().map(|version| format!(" {version} "));
    let other = other.into_iter().any(|version| result.contains(&version) && !asked.contains(&version));
    let song = !other
        && words(&found.title).contains(&words(before(&wanted.title, &["(", "[", " - "])))
        && result.contains(&words(before(&wanted.author, &[",", "&", ";"])));
    let off = if wanted.length == 0 { 0 } else { found.length.abs_diff(wanted.length) };
    match (song, other) {
        (true, _) if off <= MIRROR_SLACK_MS => 0,
        (true, _) if off <= VIDEO_SLACK_MS => 1,
        (_, false) if off <= MIRROR_SLACK_MS => 2,
        (true, _) => 3,
        (_, false) => 4,
        _ => 5,
    }
}

pub struct Sources {
    all: Vec<Arc<dyn Source>>,
    ahead: Arc<Semaphore>,
    /// Matches for mirrored tracks, by source and identifier.
    mirrors: Mutex<HashMap<String, TrackInfo>>,
}

impl Sources {
    pub fn new(sources: Vec<Arc<dyn Source>>) -> Sources {
        Sources { all: sources, ahead: Arc::new(Semaphore::new(AHEAD_LIMIT)), mirrors: Mutex::default() }
    }

    fn of(&self, info: &TrackInfo) -> Result<&Arc<dyn Source>, Failure> {
        let named = self.all.iter().find(|source| source.name() == info.source_name);
        named
            .ok_or_else(|| Failure::new(Severity::Common, format!("jade has no source named {}", info.source_name), ""))
    }

    pub fn tidy(&self) {
        self.all.iter().for_each(|source| source.tidy());
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.all.iter().map(|source| source.name()).collect()
    }

    /// Asks each source until one claims the identifier.
    pub async fn load(&self, identifier: &str) -> LoadResult {
        for source in &self.all {
            if let Some(result) = source.load(identifier).await {
                return result;
            }
        }
        LoadResult::Empty
    }

    /// The track to actually play: itself, or its match on YouTube. Skips matches in `unplayable`.
    async fn playable(&self, info: &TrackInfo, unplayable: &[String]) -> Result<TrackInfo, Failure> {
        if !self.of(info)?.mirrored(info) {
            return Ok(info.clone());
        }
        let key = format!("{}:{}", info.source_name, info.identifier);
        let fits = |found: &TrackInfo| !unplayable.contains(&found.identifier);
        if let Some(found) = crate::lock(&self.mirrors).get(&key).cloned().filter(fits) {
            return Ok(found);
        }

        // same order as LavaSrc: ISRC, YouTube Music, YouTube
        let name = format!("{} {}", info.title, info.author);
        let isrc = info.isrc.as_deref().filter(|isrc| !isrc.is_empty());
        let queries = isrc
            .map(|isrc| (true, format!("ytsearch:\"{}\"", isrc.replace('-', ""))))
            .into_iter()
            .chain([(false, format!("ytmsearch:{name}")), (false, format!("ytsearch:{name}"))]);

        let started = std::time::Instant::now();
        let mut best: Option<(u8, Track)> = None;
        for (by_isrc, query) in queries {
            let LoadResult::Search(tracks) = self.load(&query).await else { continue };
            for track in tracks.into_iter().take(MATCHES_COMPARED) {
                // a match that needs a match itself could loop forever
                if !fits(&track.info) || !self.of(&track.info).is_ok_and(|source| !source.mirrored(&track.info)) {
                    continue;
                }
                let near = info.length == 0 || track.info.length.abs_diff(info.length) <= MIRROR_SLACK_MS;
                let misfit = if by_isrc && near { 0 } else { misfit(info, &track.info) };
                if best.as_ref().is_none_or(|(least, _)| misfit < *least) {
                    best = Some((misfit, track));
                }
            }
            if best.as_ref().is_some_and(|(misfit, _)| *misfit == 0) {
                break;
            }
        }
        let Some((misfit, found)) = best else {
            return Err(Failure::new(Severity::Common, "No match was found for this track", name));
        };

        tracing::info!(
            track = key,
            plays = %format_args!("{}:{}", found.info.source_name, found.info.identifier),
            title = found.info.title,
            author = found.info.author,
            misfit,
            length_off_ms = found.info.length.abs_diff(info.length),
            ms = started.elapsed().as_millis() as u64,
            "matched"
        );
        let mut mirrors = crate::lock(&self.mirrors);
        if mirrors.len() >= MIRROR_CACHE_LIMIT {
            // just clear it when full, an LRU isn't worth it yet
            mirrors.clear();
        }
        mirrors.insert(key, found.info.clone());
        Ok(found.info)
    }

    pub async fn stream(&self, info: &TrackInfo) -> Result<Stream, Failure> {
        let mut unplayable = Vec::new();
        let mut first = None;
        loop {
            let found = match self.playable(info, &unplayable).await {
                Ok(found) => found,
                Err(failure) => return Err(first.unwrap_or(failure)),
            };
            let failure = match self.of(&found)?.stream(&found).await {
                Ok(stream) => return Ok(stream),
                Err(failure) => failure,
            };
            // try another match only if the video itself is the problem
            let matched = self.of(info)?.mirrored(info) && failure.severity == Severity::Common;
            unplayable.push(found.identifier);
            if !matched || unplayable.len() >= MATCHES_TRIED {
                return Err(first.unwrap_or(failure));
            }
            first = first.or(Some(failure));
        }
    }

    pub async fn stream_again(&self, info: &TrackInfo) -> Result<Stream, Failure> {
        let info = self.playable(info, &[]).await?;
        self.of(&info)?.stream_again(&info).await
    }

    /// In ms. For mirrored tracks that's the length of the match. 0 for streams.
    pub fn length(&self, info: &TrackInfo) -> u64 {
        if info.is_stream {
            return 0;
        }
        let key = format!("{}:{}", info.source_name, info.identifier);
        crate::lock(&self.mirrors).get(&key).map_or(info.length, |found| found.length)
    }

    /// Resolve in the background so that playing it hits the cache.
    pub fn resolve_ahead(self: &Arc<Self>, info: &TrackInfo) {
        let (Ok(_), Ok(permit)) = (self.of(info), self.ahead.clone().try_acquire_owned()) else {
            return;
        };
        let (sources, info) = (self.clone(), info.clone());
        tokio::spawn(async move {
            // errors come up again when the track is played
            let _ = sources.stream(&info).await;
            drop(permit);
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    /// Claims identifiers starting with `prefix` and gives a fixed answer.
    pub struct Fake {
        pub name: &'static str,
        pub prefix: &'static str,
        pub result: LoadResult,
        pub stream: Result<Stream, Failure>,
        /// How often `stream` was called.
        pub streamed: Arc<AtomicUsize>,
    }

    impl Source for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
            Box::pin(async move { identifier.starts_with(self.prefix).then(|| self.result.clone()) })
        }
        fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
            self.streamed.fetch_add(1, SeqCst);
            Box::pin(async move { self.stream.clone() })
        }
    }

    pub fn stream(url: &str) -> Stream {
        Stream {
            url: url.into(),
            headers: vec![],
            length: None,
            expires_at: Instant::now() + Duration::from_secs(3600),
            public_only: false,
        }
    }

    #[test]
    fn only_addresses_on_the_public_internet_are_public() {
        let public = ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111", "2001:4860:4860::8888", "::ffff:8.8.8.8"];
        let private = [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::7f00:1",
            "::7f00:1",
            "fec0::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::1",
        ];
        for address in public {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
        for address in private {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        assert!(is_ours([127, 0, 0, 1].into()) && !is_ours([8, 8, 8, 8].into()));
        let names = |url: &str| names_public_host(&reqwest::Url::parse(url).unwrap());
        assert!(names("https://files.example/a.mp3") && names("http://8.8.8.8/a.mp3"));
        assert!(!names("http://127.0.0.1/a") && !names("http://[::1]/a") && !names("http://2130706433/a"));
        assert!(!names("ftp://files.example/a.mp3") && !names("file:///etc/passwd"));
    }

    pub fn info(source: &str) -> TrackInfo {
        TrackInfo {
            identifier: "id".into(),
            is_seekable: true,
            author: "author".into(),
            length: 1000,
            is_stream: false,
            position: 0,
            title: "title".into(),
            uri: None,
            artwork_url: None,
            isrc: None,
            source_name: source.into(),
        }
    }

    fn sources() -> Sources {
        let fake = |name, prefix, result| -> Arc<dyn Source> {
            Arc::new(Fake { name, prefix, result, stream: Ok(stream(name)), streamed: Arc::default() })
        };
        Sources::new(vec![
            fake("one", "a:", LoadResult::Empty),
            fake("two", "a:", LoadResult::Search(vec![])),
            fake("three", "b:", LoadResult::Search(vec![])),
        ])
    }

    #[tokio::test]
    async fn the_first_source_that_claims_an_identifier_answers() {
        assert_eq!(sources().load("a:x").await, LoadResult::Empty);
        assert_eq!(sources().load("b:x").await, LoadResult::Search(vec![]));
    }

    #[tokio::test]
    async fn an_identifier_no_source_claims_is_empty() {
        assert_eq!(sources().load("c:x").await, LoadResult::Empty);
    }

    #[tokio::test]
    async fn a_stream_comes_from_the_source_the_track_names() {
        assert_eq!(sources().stream(&info("three")).await.unwrap().url, "three");
        let failure = sources().stream(&info("gone")).await.unwrap_err();
        assert_eq!(failure.severity, Severity::Common);
        assert!(failure.message.contains("gone"));
    }

    /// Never resolves a stream.
    struct Stuck(Arc<AtomicUsize>);

    impl Source for Stuck {
        fn name(&self) -> &'static str {
            "stuck"
        }
        fn load<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
            Box::pin(async { None })
        }
        fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
            self.0.fetch_add(1, SeqCst);
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn resolving_ahead_is_skipped_when_too_many_resolves_are_running() {
        let started = Arc::new(AtomicUsize::new(0));
        let sources = Arc::new(Sources::new(vec![Arc::new(Stuck(started.clone()))]));
        for _ in 0..AHEAD_LIMIT + 20 {
            sources.resolve_ahead(&info("stuck"));
        }
        sources.resolve_ahead(&info("gone"));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(started.load(SeqCst), AHEAD_LIMIT);
    }

    #[tokio::test]
    async fn a_refused_stream_is_asked_for_again_from_the_same_source() {
        assert_eq!(sources().stream_again(&info("three")).await.unwrap().url, "three");
        assert!(sources().stream_again(&info("gone")).await.is_err());
    }

    /// Fake YouTube that logs its searches.
    struct Tube {
        answers: Vec<(&'static str, Vec<(&'static str, u64)>)>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Source for Tube {
        fn name(&self) -> &'static str {
            "youtube"
        }
        fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
            crate::lock(&self.asked).push(identifier.to_string());
            let found = self.answers.iter().find(|(query, _)| *query == identifier);
            let tracks = found.map(|(_, tracks)| tracks.clone()).unwrap_or_default();
            let track = |(id, length): (&str, u64)| Track {
                info: TrackInfo {
                    identifier: id.into(),
                    title: "Song".into(),
                    author: "Band".into(),
                    length,
                    ..info("youtube")
                },
                details: vec![],
            };
            Box::pin(async move { Some(LoadResult::Search(tracks.into_iter().map(track).collect())) })
        }
        fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
            Box::pin(async move { Ok(stream(&info.identifier)) })
        }
    }

    /// Fake Spotify.
    struct Mirrored;

    impl Source for Mirrored {
        fn name(&self) -> &'static str {
            "spotify"
        }
        fn load<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
            Box::pin(async { None })
        }
        fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
            Box::pin(async { Err(Failure::new(Severity::Fault, "a mirrored source was asked for a stream", "")) })
        }
        fn mirrored(&self, _: &TrackInfo) -> bool {
            true
        }
    }

    type Answers = Vec<(&'static str, Vec<(&'static str, u64)>)>;

    fn mirroring(answers: Answers) -> (Arc<Sources>, Arc<Mutex<Vec<String>>>) {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let tube = Tube { answers, asked: asked.clone() };
        (Arc::new(Sources::new(vec![Arc::new(Mirrored), Arc::new(tube)])), asked)
    }

    fn song(isrc: Option<&str>) -> TrackInfo {
        TrackInfo {
            identifier: "sp1".into(),
            title: "Song".into(),
            author: "Band".into(),
            length: 200_000,
            isrc: isrc.map(str::to_string),
            ..info("spotify")
        }
    }

    #[tokio::test]
    async fn a_mirrored_track_plays_from_the_youtube_video_with_its_isrc() {
        let (sources, asked) = mirroring(vec![("ytsearch:\"GBARL9300135\"", vec![("exact", 201_000)])]);
        assert_eq!(sources.stream(&song(Some("GB-ARL-93-00135"))).await.unwrap().url, "exact");
        assert_eq!(*crate::lock(&asked), ["ytsearch:\"GBARL9300135\""]);

        // cached, no second search
        assert_eq!(sources.stream_again(&song(Some("GB-ARL-93-00135"))).await.unwrap().url, "exact");
        assert_eq!(crate::lock(&asked).len(), 1);
    }

    #[tokio::test]
    async fn without_an_isrc_match_the_title_and_author_are_searched_on_youtube_music_then_youtube() {
        let (sources, asked) = mirroring(vec![("ytsearch:Song Band", vec![("plain", 200_000)])]);
        assert_eq!(sources.stream(&song(Some("X"))).await.unwrap().url, "plain");
        assert_eq!(*crate::lock(&asked), ["ytsearch:\"X\"", "ytmsearch:Song Band", "ytsearch:Song Band"]);

        let (sources, asked) = mirroring(vec![("ytmsearch:Song Band", vec![("music", 200_000)])]);
        assert_eq!(sources.stream(&song(None)).await.unwrap().url, "music");
        assert_eq!(*crate::lock(&asked), ["ytmsearch:Song Band"]);
    }

    #[tokio::test]
    async fn a_result_of_the_tracks_length_is_preferred_to_the_first_result() {
        let answers = || {
            vec![
                ("ytsearch:\"X\"", vec![("video-with-intro", 300_000)]),
                ("ytmsearch:Song Band", vec![("live-version", 500_000), ("close", 205_000)]),
            ]
        };
        let (sources, _) = mirroring(answers());
        assert_eq!(sources.stream(&song(Some("X"))).await.unwrap().url, "close");

        // nothing close in length, so the first result wins
        let (sources, _) = mirroring(answers());
        let short = TrackInfo { length: 60_000, ..song(Some("X")) };
        assert_eq!(sources.stream(&short).await.unwrap().url, "video-with-intro");
    }

    #[test]
    fn a_karaoke_version_is_not_the_song() {
        let named = |title: &str, author: &str, seconds: u64| TrackInfo {
            title: title.into(),
            author: author.into(),
            length: seconds * 1000,
            ..info("youtube")
        };
        let song = named("Hotline Bling", "Drake", 267);
        for (found, expected) in [
            (named("Drake – Hotline Bling (Lyrics)", "Music Lyrics channel", 268), 0),
            (named("Hotline Bling", "Drake - Topic", 267), 0),
            (named("Drake - Hotline Bling", "Drake", 296), 1),
            (named("Hotline Bling", "Carlos Zaur", 260), 2),
            (named("Hotline Bling 10 hours", "Drake", 36_000), 3),
            (named("One Dance", "Drake", 173), 4),
            (named("Hotline Bling (By Drake)", "ZZang KARAOKE", 256), 5),
            (named("Hotline Bling (sped up)", "Drake", 260), 5),
        ] {
            assert_eq!(misfit(&song, &found), expected, "{} by {}", found.title, found.author);
        }
        // asked for by name
        let live = named("Hello (Live at the Royal Albert Hall)", "Adele", 300);
        assert_eq!(misfit(&live, &named("Hello (Live)", "Adele", 300)), 0);
        let several = named("Rich Flex", "Drake & 21 Savage", 239);
        assert_eq!(misfit(&several, &named("Rich Flex", "Drake", 239)), 0);
    }

    #[tokio::test]
    async fn a_mirrored_track_with_no_match_fails_with_a_reason() {
        let (sources, asked) = mirroring(vec![]);
        let failure = sources.stream(&song(None)).await.unwrap_err();
        assert_eq!(failure.severity, Severity::Common);
        assert_eq!(failure.message, "No match was found for this track");
        assert_eq!(crate::lock(&asked).len(), 2);
    }

    /// Finds two videos but only plays the second.
    struct Picky;

    impl Source for Picky {
        fn name(&self) -> &'static str {
            "youtube"
        }
        fn load<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
            let track = |id: &str| Track {
                info: TrackInfo { identifier: id.into(), length: 200_000, ..info("youtube") },
                details: vec![],
            };
            Box::pin(async move { Some(LoadResult::Search(vec![track("adults-only"), track("anyone")])) })
        }
        fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
            Box::pin(async move {
                match info.identifier.as_str() {
                    "anyone" => Ok(stream("anyone")),
                    _ => Err(Failure::new(Severity::Common, "Sign in to confirm your age", "LOGIN_REQUIRED")),
                }
            })
        }
    }

    #[tokio::test]
    async fn a_match_that_cannot_be_played_gives_way_to_the_next() {
        let sources = Sources::new(vec![Arc::new(Mirrored), Arc::new(Picky)]);
        assert_eq!(sources.stream(&song(None)).await.unwrap().url, "anyone");
        // remembered, and a direct link still fails with YouTube's reason
        assert_eq!(sources.playable(&song(None), &[]).await.unwrap().identifier, "anyone");
        let itself = TrackInfo { identifier: "adults-only".into(), ..info("youtube") };
        assert_eq!(sources.stream(&itself).await.unwrap_err().message, "Sign in to confirm your age");
    }

    #[tokio::test]
    async fn resolving_ahead_finds_the_match_of_a_mirrored_track() {
        let (sources, asked) = mirroring(vec![("ytmsearch:Song Band", vec![("music", 200_000)])]);
        sources.resolve_ahead(&song(None));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*crate::lock(&asked), ["ytmsearch:Song Band"]);
    }

    #[test]
    fn names_are_listed_in_order() {
        assert_eq!(sources().names(), ["one", "two", "three"]);
    }
}
