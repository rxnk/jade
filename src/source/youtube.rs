//! YouTube through InnerTube: search, links, playlists and streams.
//!
//! Parsers index into `serde_json::Value`, which gives `Null` for anything missing, so odd
//! responses lose tracks but never panic.
//!
//! Player requests use the visionOS client, like yt-dlp. ANDROID_VR also returns plain URLs, but
//! they 403 after the first MB or so.
//!
//! Whether a stream works depends on the visitor token. About one in five is no good for label
//! videos (22 of 100 on a server, 2026-12-21), so a refused token is swapped for a new one, see
//! `fast_stream`. We always request the last byte before trusting a URL. Downloads without a range
//! are throttled to 6 KB/s.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{
    BoxFuture, Failure, LoadResult, Severity, Source, Stream, media_client,
    ytdlp::{self, YtDlp},
};
use crate::{
    lock,
    track::{Track, TrackInfo},
};

const WATCH_URL: &str = "https://www.youtube.com/watch?v=";
const API_URL: &str = "https://youtubei.googleapis.com/youtubei/v1";
const MUSIC_URL: &str = "https://music.youtube.com/youtubei/v1";

// VR and Remix are from lavalink-devs/youtube-source, visionOS from yt-dlp. VR does search and
// browse, visionOS the player requests.
const VISION_VERSION: &str = "1.02";
const VISION_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const VR_VERSION: &str = "1.64.34";
const VR_USER_AGENT: &str =
    "com.google.android.apps.youtube.vr.pico/1.64.34 (Linux; U; Android 10; en_US; A8110 Build/5.13.7) gzip";
const REMIX_VERSION: &str = "1.20240724.00.00";
const SEARCH_PARAMS: &str = "EgIQAfABAQ==";
const MUSIC_SEARCH_PARAMS: &str = "Eg-KAQwIARAAGAAgACgAMABqChADEAQQCRAFEAo=";

/// 20 videos per page, so 500 tracks.
pub const MAX_PLAYLIST_PAGES: usize = 25;
pub const SEARCH_CACHE_LIMIT: usize = 1000;
const SEARCH_CACHE_FOR: Duration = Duration::from_secs(300);
pub const STREAM_CACHE_LIMIT: usize = 2000;
/// Don't hand out streams that expire sooner than this.
const STREAM_MARGIN: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How many new visitor tokens to try for one video.
const FRESH_VISITORS: usize = 4;

enum Client {
    Vr,
    Music,
    /// With a visitor token once we have one.
    Vision(Option<String>),
}

#[derive(Default)]
struct StreamCache(HashMap<String, Stream>);

impl StreamCache {
    fn tidy(&mut self) {
        let soon = Instant::now() + STREAM_MARGIN;
        self.0.retain(|_, stream| stream.expires_at > soon);
        self.0.shrink_to_fit();
    }

    fn get(&self, id: &str) -> Option<Stream> {
        self.0.get(id).filter(|stream| stream.expires_at > Instant::now() + STREAM_MARGIN).cloned()
    }

    fn put(&mut self, id: String, stream: Stream) {
        if self.0.len() >= STREAM_CACHE_LIMIT {
            self.tidy();
        }
        if self.0.len() >= STREAM_CACHE_LIMIT {
            // just clear it when full
            self.0.clear();
        }
        self.0.insert(id, stream);
    }

    #[cfg(all(test, unix))]
    fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Default)]
struct SearchCache(HashMap<String, (Instant, LoadResult)>);

impl SearchCache {
    fn tidy(&mut self) {
        self.0.retain(|_, (at, _)| at.elapsed() < SEARCH_CACHE_FOR);
        self.0.shrink_to_fit();
    }

    fn get(&self, identifier: &str) -> Option<LoadResult> {
        self.0.get(identifier).filter(|(at, _)| at.elapsed() < SEARCH_CACHE_FOR).map(|(_, result)| result.clone())
    }

    fn put(&mut self, identifier: String, result: LoadResult) {
        if self.0.len() >= SEARCH_CACHE_LIMIT {
            self.tidy();
        }
        if self.0.len() >= SEARCH_CACHE_LIMIT {
            // just clear it when full
            self.0.clear();
        }
        self.0.insert(identifier, (Instant::now(), result));
    }

    #[cfg(all(test, unix))]
    fn len(&self) -> usize {
        self.0.len()
    }
}

pub struct YouTube {
    http: reqwest::Client,
    api: String,
    music: String,
    searches: Mutex<SearchCache>,
    fallback: YtDlp,
    visitor: Mutex<Option<String>>,
    streams: Mutex<StreamCache>,
    /// One lock per video, so concurrent requests share the work.
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl YouTube {
    pub fn new() -> YouTube {
        YouTube::with_endpoints(API_URL.to_string(), MUSIC_URL.to_string())
    }

    pub fn with_endpoints(api: String, music: String) -> YouTube {
        // one client for everything, so searches reuse the open HTTP/2 connection
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .pool_idle_timeout(None)
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        YouTube {
            http,
            api,
            music,
            searches: Mutex::default(),
            fallback: YtDlp::new("yt-dlp".into(), None),
            visitor: Mutex::default(),
            streams: Mutex::default(),
            flights: Mutex::default(),
        }
    }

    pub fn with_fallback(mut self, ytdlp: YtDlp) -> YouTube {
        self.fallback = ytdlp;
        self
    }

    /// Opens the connections early so the first search is fast.
    pub async fn warm_up(&self) {
        for url in [&self.api, &self.music] {
            if let Err(error) = self.http.head(url).send().await {
                tracing::warn!(url, %error, "could not reach YouTube at startup");
            }
        }
    }

    /// Returns the body whatever the status, because YouTube explains errors there.
    async fn post(&self, url: String, mut fields: Value, client: Client) -> Result<Vec<u8>, Failure> {
        let request = self.http.post(format!("{url}?prettyPrint=false")).header("Content-Type", "application/json");
        let (mut identity, request) = match client {
            Client::Music => (
                json!({"clientName": "WEB_REMIX", "clientVersion": REMIX_VERSION}),
                request.header("Referer", "music.youtube.com"),
            ),
            Client::Vr => (
                json!({
                    "clientName": "ANDROID_VR", "clientVersion": VR_VERSION, "androidSdkVersion": 29,
                    "deviceMake": "Pico", "deviceModel": "A8110", "osName": "Android", "osVersion": "10"
                }),
                request.header("User-Agent", VR_USER_AGENT),
            ),
            Client::Vision(visitor) => {
                let mut identity = json!({
                    "clientName": "VISIONOS", "clientVersion": VISION_VERSION, "deviceMake": "Apple",
                    "deviceModel": "RealityDevice17,1", "osName": "visionOS", "osVersion": "26.5.23O471"
                });
                if let Some(token) = visitor {
                    identity["visitorData"] = token.into();
                }
                (identity, request.header("User-Agent", VISION_USER_AGENT))
            }
        };
        identity["hl"] = "en".into();
        identity["gl"] = "US".into();
        fields["context"] = json!({"client": identity});
        let unreachable =
            |e: reqwest::Error| Failure::new(Severity::Suspicious, "YouTube could not be reached", e.to_string());
        let response = request.body(fields.to_string()).send().await.map_err(unreachable)?;
        Ok(response.bytes().await.map_err(unreachable)?.to_vec())
    }

    async fn search_videos(&self, query: &str) -> Result<Vec<Track>, Failure> {
        let fields = json!({"query": query, "params": SEARCH_PARAMS});
        parse_search(&self.post(format!("{}/search", self.api), fields, Client::Vr).await?)
    }

    async fn search_music(&self, query: &str) -> Result<Vec<Track>, Failure> {
        let fields = json!({"query": query, "params": MUSIC_SEARCH_PARAMS});
        parse_music_search(&self.post(format!("{}/search", self.music), fields, Client::Music).await?)
    }

    async fn search(&self, identifier: &str, query: String, music: bool) -> LoadResult {
        if let Some(hit) = lock(&self.searches).get(identifier) {
            return hit;
        }
        let started = Instant::now();
        let videos = if music { None } else { Some(self.search_videos(&query).await) };
        // YouTube says "no results" when it wants a signed-in adult, but YouTube Music answers. Not for
        // quoted searches (ISRCs), those have to stay exact.
        let (via, response) = match videos {
            Some(Ok(tracks)) if tracks.is_empty() && !query.starts_with('"') => {
                ("music, youtube had none", Ok(self.search_music(&query).await.unwrap_or_default()))
            }
            Some(videos) => ("youtube", videos),
            None => ("music", self.search_music(&query).await),
        };
        let found = response.as_ref().map_or(0, Vec::len);
        tracing::debug!(identifier, via, found, ms = started.elapsed().as_millis() as u64, "youtube search");
        match response {
            Ok(tracks) if tracks.is_empty() => LoadResult::Empty,
            Ok(tracks) => {
                let result = LoadResult::Search(tracks);
                lock(&self.searches).put(identifier.to_string(), result.clone());
                result
            }
            Err(failure) => LoadResult::Error(failure),
        }
    }

    /// New clients get "Sign in to confirm you're not a bot". That response includes a visitor token,
    /// and sending it along gets us through.
    async fn player(&self, id: &str) -> Result<Vec<u8>, Failure> {
        let fields = json!({"videoId": id, "contentCheckOk": true, "racyCheckOk": true});
        let mut tries = 0;
        loop {
            let sent = lock(&self.visitor).clone();
            let body = self.post(format!("{}/player", self.api), fields.clone(), Client::Vision(sent.clone())).await?;
            let value: Value = serde_json::from_slice(&body).unwrap_or_default();
            let offered = value["responseContext"]["visitorData"].as_str();
            let refused = value["playabilityStatus"]["status"] == "LOGIN_REQUIRED";
            tries += 1;
            match offered {
                Some(token) if refused && tries < 2 && sent.as_deref() != Some(token) => {
                    *lock(&self.visitor) = Some(token.to_string());
                }
                _ => return Ok(body),
            }
        }
    }

    async fn video(&self, id: &str) -> LoadResult {
        match self.player(id).await.and_then(|body| parse_video(&body)) {
            Ok(track) => LoadResult::Track(track),
            Err(failure) => LoadResult::Error(failure),
        }
    }

    /// Without yt-dlp. If the stream is refused, drop the visitor token and try again with the next one
    /// (see the top of the file).
    async fn fast_stream(&self, id: &str) -> Result<Stream, Failure> {
        let mut fresh = 0;
        loop {
            let answer = self.player(id).await?;
            if let Some(manifest) = live_manifest(&answer) {
                return self.live_stream(&manifest).await;
            }
            let found = parse_player(&answer)?;
            let used = lock(&self.visitor).clone();
            match self.servable(found).await {
                Err(failure) if fresh < FRESH_VISITORS => {
                    fresh += 1;
                    let mut held = lock(&self.visitor);
                    // unless someone else already replaced it
                    if *held == used {
                        *held = None;
                    }
                    tracing::info!(
                        id,
                        cause = failure.cause,
                        fresh,
                        "youtube visitor token dropped after a refused stream"
                    );
                }
                served => return served,
            }
        }
    }

    async fn live_stream(&self, manifest: &str) -> Result<Stream, Failure> {
        let failed = |cause: String| Failure::new(Severity::Suspicious, "YouTube refused the live stream", cause);
        let asked = async {
            let response = media_client().get(manifest).send().await?.error_for_status()?;
            response.text().await
        };
        let versions = tokio::time::timeout(PROBE_TIMEOUT, asked).await;
        let versions = versions.map_err(|_| failed("timed out".to_string()))?.map_err(|e| failed(e.to_string()))?;
        let url = live_audio(&versions).ok_or_else(|| failed("it has no version of sound alone".to_string()))?;
        Ok(Stream {
            url: url.to_string(),
            headers: Vec::new(),
            length: None,
            expires_at: ytdlp::expires_at(manifest),
            public_only: false,
        })
    }

    /// Through yt-dlp: slower, but it can use cookies and plugins.
    async fn sturdy_stream(&self, id: &str) -> Result<Stream, Failure> {
        self.servable(self.fallback.stream(&format!("{WATCH_URL}{id}")).await?).await
    }

    /// Checks that YouTube serves the whole file by requesting its last byte. Otherwise the track could
    /// stop a minute in.
    async fn servable(&self, stream: Stream) -> Result<Stream, Failure> {
        let Some(last) = stream.length.and_then(|length| length.checked_sub(1)) else { return Ok(stream) };
        let refused = |cause: String| Failure::new(Severity::Suspicious, "YouTube refused the stream", cause);
        // same client as the deck, so the connection is already open
        let mut probe = media_client().get(&stream.url).header("Range", format!("bytes={last}-{last}"));
        for (name, value) in &stream.headers {
            probe = probe.header(name, value);
        }
        let answer = async {
            let response = probe.send().await?;
            let status = response.status();
            // read it all so the connection can be reused
            response.bytes().await.map(|_| status)
        };
        match tokio::time::timeout(PROBE_TIMEOUT, answer).await {
            Ok(Ok(status)) if status.is_success() => Ok(stream),
            Ok(Ok(status)) => Err(refused(format!("HTTP {} at the end of the file", status.as_u16()))),
            Ok(Err(e)) => Err(refused(e.to_string())),
            Err(_) => Err(refused(format!("no answer in {PROBE_TIMEOUT:?}"))),
        }
    }

    /// The fast way first, then yt-dlp. `fast: false` skips to yt-dlp.
    async fn resolve(&self, id: &str, fast: bool) -> Result<Stream, Failure> {
        let started = Instant::now();
        let first = if fast { Some(self.fast_stream(id).await) } else { None };
        let (via, result) = match first {
            Some(Ok(stream)) => ("fast", Ok(stream)),
            failed => {
                let first = failed.and_then(Result::err);
                if let Some(first) = &first {
                    tracing::debug!(id, message = first.message, cause = first.cause, "youtube fast stream failed");
                }
                let second = self.sturdy_stream(id).await;
                // keep YouTube's message and add yt-dlp's to the cause
                let both = |second: Failure| match first {
                    Some(first) => Failure { cause: format!("{}; yt-dlp: {}", first.cause, second.cause), ..first },
                    None => second,
                };
                ("yt-dlp", second.map_err(both))
            }
        };
        let ms = started.elapsed().as_millis() as u64;
        match &result {
            Ok(_) => tracing::debug!(id, via, ms, "youtube stream resolved"),
            Err(failure) => {
                tracing::warn!(id, ms, message = failure.message, cause = failure.cause, "youtube stream not resolved")
            }
        }
        result
    }

    async fn cached_stream(&self, info: &TrackInfo, fast: bool) -> Result<Stream, Failure> {
        let id = &info.identifier;
        if !is_video_id(id) {
            return Err(Failure::new(Severity::Common, "This track has no YouTube video id", id.as_str()));
        }
        let flight = {
            let mut flights = lock(&self.flights);
            // clean up locks nobody holds, including cancelled ones
            flights.retain(|_, flight| Arc::strong_count(flight) > 1);
            flights.entry(id.clone()).or_default().clone()
        };
        let _turn = flight.lock().await;
        if fast && let Some(hit) = lock(&self.streams).get(id) {
            tracing::debug!(id, "youtube stream from the cache");
            return Ok(hit);
        }
        let stream = self.resolve(id, fast).await?;
        lock(&self.streams).put(id.clone(), stream.clone());
        Ok(stream)
    }

    /// Mixes have no playlist page, they come with the watch page.
    async fn mix(&self, id: &str, video: &str) -> LoadResult {
        let fields = json!({"videoId": video, "playlistId": id});
        let mix = self.post(format!("{}/next", self.api), fields, Client::Vr).await.and_then(|body| parse_mix(&body));
        match mix {
            Ok(mix) if !mix.tracks.is_empty() => LoadResult::Playlist {
                name: mix.name.unwrap_or_else(|| "YouTube mix".to_string()),
                selected: mix.tracks.iter().position(|t| t.info.identifier == video).map_or(-1, |index| index as i32),
                tracks: mix.tracks,
                plugin_info: json!({}),
            },
            // no mix for this one, just load the video
            _ => self.video(video).await,
        }
    }

    async fn playlist(&self, id: &str, selected: Option<String>) -> LoadResult {
        let mut fields = json!({"browseId": format!("VL{id}")});
        let (mut name, mut tracks) = (None, Vec::new());
        for _ in 0..MAX_PLAYLIST_PAGES {
            let page = self
                .post(format!("{}/browse", self.api), fields, Client::Vr)
                .await
                .and_then(|body| parse_playlist(&body));
            let page = match page {
                Ok(page) => page,
                Err(failure) if tracks.is_empty() => return LoadResult::Error(failure),
                Err(failure) => {
                    tracing::warn!(playlist = id, loaded = tracks.len(), cause = failure.message, "playlist cut short");
                    break;
                }
            };
            name = name.or(page.name);
            tracks.extend(page.tracks);
            match page.continuation {
                Some(token) => fields = json!({"continuation": token}),
                None => break,
            }
        }
        if tracks.is_empty() {
            return LoadResult::Empty;
        }
        let selected = selected.and_then(|video| tracks.iter().position(|t| t.info.identifier == video));
        LoadResult::Playlist {
            name: name.unwrap_or_else(|| "YouTube playlist".to_string()),
            selected: selected.map_or(-1, |index| index as i32),
            tracks,
            plugin_info: json!({}),
        }
    }
}

impl Source for YouTube {
    fn tidy(&self) {
        lock(&self.searches).tidy();
        lock(&self.streams).tidy();
        lock(&self.flights).retain(|_, flight| Arc::strong_count(flight) > 1);
    }

    fn name(&self) -> &'static str {
        "youtube"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            Some(match classify(identifier)? {
                Request::Search(query) => self.search(identifier, query, false).await,
                Request::MusicSearch(query) => self.search(identifier, query, true).await,
                Request::Video(id) => self.video(&id).await,
                Request::Playlist { id, selected } => self.playlist(&id, selected).await,
                Request::Mix { id, video } => self.mix(&id, &video).await,
            })
        })
    }

    fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(self.cached_stream(info, true))
    }

    fn stream_again<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        // that URL passed our check and still failed, so go straight to yt-dlp
        Box::pin(self.cached_stream(info, false))
    }
}

#[derive(Debug, PartialEq)]
pub enum Request {
    Search(String),
    MusicSearch(String),
    Video(String),
    Playlist {
        id: String,
        selected: Option<String>,
    },
    /// An auto-generated mix.
    Mix {
        id: String,
        video: String,
    },
}

/// `None` if it isn't a YouTube link.
pub fn classify(identifier: &str) -> Option<Request> {
    let query = |text: &str| Some(text.trim().to_string()).filter(|q| !q.is_empty());
    if let Some(text) = identifier.strip_prefix("ytsearch:") {
        return query(text).map(Request::Search);
    }
    if let Some(text) = identifier.strip_prefix("ytmsearch:") {
        return query(text).map(Request::MusicSearch);
    }

    let url = reqwest::Url::parse(identifier).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let host = url.host_str()?;
    let host = ["www.", "m.", "music."].iter().find_map(|p| host.strip_prefix(p)).unwrap_or(host);
    let param = |name: &str| url.query_pairs().find(|(key, _)| key == name).map(|(_, value)| value.into_owned());
    let video = |id: &str| is_video_id(id).then(|| id.to_string());
    let mut path = url.path().trim_matches('/').splitn(2, '/');
    let (first, second) = (path.next().unwrap_or_default(), path.next().unwrap_or_default());

    match (host, first) {
        ("youtu.be", id) => video(id).map(Request::Video),
        ("youtube.com", "watch") => {
            let id = video(&param("v")?)?;
            match param("list").filter(|list| is_list_id(list)) {
                Some(list) if list.starts_with("RD") => Some(Request::Mix { id: list, video: id }),
                Some(list) => Some(Request::Playlist { id: list, selected: Some(id) }),
                None => Some(Request::Video(id)),
            }
        }
        ("youtube.com", "playlist") => {
            param("list").filter(|list| is_list_id(list)).map(|id| Request::Playlist { id, selected: None })
        }
        ("youtube.com", "shorts" | "live" | "embed" | "v") => video(second).map(Request::Video),
        _ => None,
    }
}

fn is_list_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_video_id(id: &str) -> bool {
    id.len() == 11 && is_list_id(id)
}

/// Parses `3:34` or `1:02:03`.
pub fn duration_ms(text: &str) -> Option<u64> {
    let parts: Vec<&str> = text.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut seconds = 0u64;
    for part in parts {
        seconds = seconds.checked_mul(60)?.checked_add(part.parse::<u64>().ok()?)?;
    }
    seconds.checked_mul(1000)
}

fn json(body: &[u8]) -> Result<Value, Failure> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|e| Failure::new(Severity::Suspicious, "YouTube sent a response jade cannot read", e.to_string()))?;
    match value["error"]["message"].as_str() {
        Some(message) => Err(Failure::new(Severity::Suspicious, message, value["error"].to_string())),
        None => Ok(value),
    }
}

/// Text is either `simpleText` or a list of `runs`.
fn text(value: &Value) -> Option<&str> {
    value["simpleText"].as_str().or_else(|| value["runs"][0]["text"].as_str())
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// No `length` means it's live.
fn track(id: &Value, title: Option<&str>, author: Option<&str>, length: Option<u64>) -> Option<Track> {
    let id = id.as_str().filter(|id| is_video_id(id))?;
    Some(Track {
        info: TrackInfo {
            identifier: id.to_string(),
            is_seekable: length.is_some(),
            author: author.unwrap_or("Unknown artist").to_string(),
            length: length.unwrap_or(i64::MAX as u64),
            is_stream: length.is_none(),
            position: 0,
            title: title?.to_string(),
            uri: Some(format!("{WATCH_URL}{id}")),
            artwork_url: Some(format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")),
            isrc: None,
            source_name: "youtube".to_string(),
        },
        details: Vec::new(),
    })
}

pub fn parse_search(body: &[u8]) -> Result<Vec<Track>, Failure> {
    let value = json(body)?;
    let sections = items(&value["contents"]["sectionListRenderer"]["contents"]);
    Ok(sections
        .flat_map(|section| items(&section["itemSectionRenderer"]["contents"]))
        .filter_map(|item| {
            let video = &item["compactVideoRenderer"];
            let author = text(&video["longBylineText"]).or_else(|| text(&video["shortBylineText"]));
            track(&video["videoId"], text(&video["title"]), author, text(&video["lengthText"]).and_then(duration_ms))
        })
        .collect())
}

pub fn parse_music_search(body: &[u8]) -> Result<Vec<Track>, Failure> {
    let value = json(body)?;
    let tab = &value["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"];
    Ok(items(&tab["sectionListRenderer"]["contents"])
        .flat_map(|section| items(&section["musicShelfRenderer"]["contents"]))
        .filter_map(|item| {
            let columns = &item["musicResponsiveListItemRenderer"]["flexColumns"];
            let runs = |column: usize| &columns[column]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"];
            let title = &runs(0)[0];
            // second column: artist • album • 3:34
            let length = items(runs(1)).last().and_then(|run| run["text"].as_str()).and_then(duration_ms);
            track(
                &title["navigationEndpoint"]["watchEndpoint"]["videoId"],
                title["text"].as_str(),
                runs(1)[0]["text"].as_str(),
                // no length, not a song
                Some(length?),
            )
        })
        .collect())
}

pub struct PlaylistPage {
    /// First page only.
    pub name: Option<String>,
    pub tracks: Vec<Track>,
    pub continuation: Option<String>,
}

pub fn parse_playlist(body: &[u8]) -> Result<PlaylistPage, Failure> {
    let value = json(body)?;
    let tab = &value["contents"]["singleColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]["content"];
    let first = &tab["sectionListRenderer"]["contents"][0]["playlistVideoListRenderer"];
    let list = if first.is_null() { &value["continuationContents"]["playlistVideoListContinuation"] } else { first };

    let tracks = items(&list["contents"])
        .filter_map(|item| {
            let video = &item["playlistVideoRenderer"];
            // no isPlayable: removed or blocked. No author: region blocked
            if video["isPlayable"].is_null() || video["shortBylineText"].is_null() {
                return None;
            }
            let seconds = video["lengthSeconds"].as_str().and_then(|s| s.parse::<u64>().ok());
            track(&video["videoId"], text(&video["title"]), text(&video["shortBylineText"]), seconds.map(|s| s * 1000))
        })
        .collect();
    Ok(PlaylistPage {
        name: text(&value["header"]["playlistHeaderRenderer"]["title"]).map(str::to_string),
        tracks,
        continuation: list["continuations"][0]["nextContinuationData"]["continuation"].as_str().map(str::to_string),
    })
}

pub fn parse_mix(body: &[u8]) -> Result<PlaylistPage, Failure> {
    let value = json(body)?;
    let mix = &value["contents"]["singleColumnWatchNextResults"]["playlist"]["playlist"];
    let tracks = items(&mix["contents"])
        .filter_map(|item| {
            let video = &item["playlistPanelVideoRenderer"];
            let length = text(&video["lengthText"]).and_then(duration_ms);
            track(&video["videoId"], text(&video["title"]), text(&video["shortBylineText"]), length)
        })
        .collect();
    Ok(PlaylistPage { name: mix["title"].as_str().map(str::to_string), tracks, continuation: None })
}

/// Fails if YouTube won't play it.
fn playable(body: &[u8]) -> Result<Value, Failure> {
    let value = json(body)?;
    let status = &value["playabilityStatus"];
    match status["status"].as_str() {
        Some("OK") => Ok(value),
        Some(other) => {
            let reason = status["reason"].as_str().unwrap_or("This video cannot be played");
            Err(Failure::new(Severity::Common, reason, other))
        }
        None => Err(Failure::new(Severity::Suspicious, "YouTube sent no playability status", "")),
    }
}

/// `None` if it isn't live.
fn live_manifest(body: &[u8]) -> Option<String> {
    let value = playable(body).ok()?;
    let live = value["videoDetails"]["isLive"] == true;
    value["streamingData"]["hlsManifestUrl"].as_str().filter(|_| live).map(str::to_string)
}

/// Audio only: 234 is 128 kbps AAC, 233 is 48.
fn live_audio(versions: &str) -> Option<&str> {
    let attribute = |line: &str, name: &str| -> Option<std::ops::Range<usize>> {
        let start = line.find(name)? + name.len();
        Some(start..start + line[start..].find('"')?)
    };
    let sound = versions.lines().filter(|line| line.starts_with("#EXT-X-MEDIA:") && line.contains("TYPE=AUDIO"));
    let sound = sound.filter_map(|line| {
        let group = attribute(line, "GROUP-ID=\"").map_or("", |at| &line[at]);
        Some((group, &line[attribute(line, "URI=\"")?]))
    });
    sound.max_by_key(|(group, _)| *group).map(|(_, url)| url)
}

pub fn parse_player(body: &[u8]) -> Result<Stream, Failure> {
    let value = playable(body)?;
    let best = items(&value["streamingData"]["adaptiveFormats"])
        .filter(|format| format["mimeType"].as_str().is_some_and(|mime| mime.starts_with("audio/")))
        // skip dubs, they're marked as not the default
        .filter(|format| format["audioTrack"]["audioIsDefault"] != false)
        .filter_map(|format| {
            // no `url` means it needs the player script to decrypt
            let url = format["url"].as_str().filter(|url| url.starts_with("http"))?;
            let length = format["contentLength"].as_str()?.parse::<u64>().ok().filter(|length| *length > 0)?;
            // Prefer Opus because we can pass it through, then the higher bitrate
            let opus = format["mimeType"].as_str().is_some_and(|mime| mime.contains("opus"));
            Some(((opus, format["bitrate"].as_u64().unwrap_or(0)), url, length))
        })
        .max_by_key(|(rank, ..)| *rank);
    let (_, url, length) =
        best.ok_or_else(|| Failure::new(Severity::Suspicious, "YouTube sent no audio stream jade can read", ""))?;
    let headers = vec![("User-Agent".to_string(), VISION_USER_AGENT.to_string())];
    Ok(Stream {
        url: url.to_string(),
        headers,
        length: Some(length),
        expires_at: ytdlp::expires_at(url),
        public_only: false,
    })
}

pub fn parse_video(body: &[u8]) -> Result<Track, Failure> {
    let value = playable(body)?;
    let details = &value["videoDetails"];
    let seconds = details["lengthSeconds"].as_str().and_then(|s| s.parse::<u64>().ok());
    let live = details["isLive"].as_bool().unwrap_or(false) || seconds == Some(0);
    let length = if live { None } else { seconds.map(|s| s * 1000) };
    track(&details["videoId"], details["title"].as_str(), details["author"].as_str(), length)
        .ok_or_else(|| Failure::new(Severity::Suspicious, "YouTube sent a video without details", ""))
}

// the fake yt-dlp is a shell script
#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn a_live_stream_is_read_from_its_best_version_of_sound_alone() {
        let versions = "#EXTM3U\n\
            #EXT-X-MEDIA:URI=\"https://m.example/233/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Default\"\n\
            #EXT-X-MEDIA:URI=\"https://m.example/234/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Default\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=507418,AUDIO=\"233\"\nhttps://m.example/229/index.m3u8\n";
        assert_eq!(super::live_audio(versions), Some("https://m.example/234/index.m3u8"));
        assert_eq!(super::live_audio("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nhttps://m.example/1\n"), None);

        let answer = |live: bool| {
            let url = "https://m.example/master.m3u8";
            serde_json::json!({"playabilityStatus": {"status": "OK"}, "videoDetails": {"isLive": live},
                "streamingData": {"hlsManifestUrl": url}})
            .to_string()
        };
        assert_eq!(super::live_manifest(answer(true).as_bytes()).as_deref(), Some("https://m.example/master.m3u8"));
        assert_eq!(super::live_manifest(answer(false).as_bytes()), None);
    }

    use super::*;

    pub fn fixture(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/fixtures/innertube/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn well_formed(tracks: &[Track]) {
        for track in tracks {
            let info = &track.info;
            assert!(!info.title.is_empty() && !info.author.is_empty(), "{info:?}");
            assert_eq!(info.identifier.len(), 11, "{info:?}");
            assert!(info.length > 0 && !info.is_stream && info.is_seekable, "{info:?}");
            assert_eq!(info.source_name, "youtube");
            assert_eq!(
                info.uri.as_deref(),
                Some(format!("https://www.youtube.com/watch?v={}", info.identifier).as_str())
            );
            assert_eq!(
                info.artwork_url.as_deref(),
                Some(format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", info.identifier).as_str())
            );
            assert!(track.details.is_empty());
        }
    }

    // fake InnerTube

    use crate::source::{LoadResult, Source};
    use axum::{Json, Router, extract::State, routing::post};
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<(&'static str, Value)>>>;

    /// Serves the fixtures and logs every request.
    async fn innertube(search: &'static str) -> (YouTube, Log) {
        let log = Log::default();
        let answer = move |route: &'static str, file: &'static str| {
            post(move |State(log): State<Log>, Json(body): Json<Value>| async move {
                let file = if body["continuation"].is_string() { "playlist-next.json" } else { file };
                // a video without a mix
                let file = if body["playlistId"] == "RDxxxxxxxxxxx" { "empty.json" } else { file };
                log.lock().unwrap().push((route, body));
                fixture(file)
            })
        };
        let app = Router::new()
            .route("/api/search", answer("search", search))
            .route("/music/search", answer("music", "music-search.json"))
            .route("/api/player", answer("player", "player.json"))
            .route("/api/browse", answer("browse", "playlist.json"))
            .route("/api/next", answer("next", "mix.json"))
            .with_state(log.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());
        (YouTube::with_endpoints(format!("http://{address}/api"), format!("http://{address}/music")), log)
    }

    #[tokio::test]
    async fn a_search_asks_innertube_once_and_then_answers_from_the_cache() {
        let (youtube, log) = innertube("search.json").await;
        let LoadResult::Search(tracks) = youtube.load("ytsearch:never gonna give you up").await.unwrap() else {
            panic!("not a search result")
        };
        assert!(tracks.len() >= 5);
        {
            let log = log.lock().unwrap();
            let (route, body) = &log[0];
            assert_eq!(*route, "search");
            assert_eq!(body["query"], "never gonna give you up");
            assert_eq!(body["context"]["client"]["clientName"], "ANDROID_VR");
            assert_eq!(body["params"], "EgIQAfABAQ==");
        }
        assert_eq!(youtube.load("ytsearch:never gonna give you up").await, Some(LoadResult::Search(tracks)));
        assert_eq!(log.lock().unwrap().len(), 1);
        youtube.load("ytsearch:something else").await;
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_search_youtube_finds_nothing_for_is_asked_of_youtube_music() {
        let (youtube, log) = innertube("empty.json").await;
        let Some(LoadResult::Search(tracks)) = youtube.load("ytsearch:like a virgin fakemink").await else {
            panic!("not a search result")
        };
        assert_eq!(tracks[0].info.identifier, "lYBUbBu4W08");
        let asked = || log.lock().unwrap().iter().map(|(route, _)| *route).collect::<Vec<_>>();
        assert_eq!(asked(), ["search", "music"]);
        assert_eq!(log.lock().unwrap()[1].1["query"], "like a virgin fakemink");
        youtube.load("ytsearch:like a virgin fakemink").await;
        assert_eq!(asked().len(), 2, "the answer is cached");
    }

    #[tokio::test]
    async fn a_music_search_goes_to_youtube_music() {
        let (youtube, log) = innertube("search.json").await;
        let LoadResult::Search(tracks) = youtube.load("ytmsearch:rick").await.unwrap() else {
            panic!("not a search result")
        };
        assert_eq!(tracks[0].info.identifier, "lYBUbBu4W08");
        let log = log.lock().unwrap();
        assert_eq!(log[0].0, "music");
        assert_eq!(log[0].1["context"]["client"]["clientName"], "WEB_REMIX");
    }

    #[tokio::test]
    async fn a_video_link_is_one_track() {
        let (youtube, log) = innertube("search.json").await;
        let LoadResult::Track(track) = youtube.load("https://youtu.be/dQw4w9WgXcQ").await.unwrap() else {
            panic!("not a track")
        };
        // the fake always answers with this video
        assert_eq!(track.info.identifier, "kJQP7kiw5Fk");
        let log = log.lock().unwrap();
        assert_eq!(log[0].1["videoId"], "dQw4w9WgXcQ");
        assert_eq!(log[0].1["context"]["client"]["clientName"], "VISIONOS");
    }

    #[tokio::test]
    async fn a_playlist_follows_continuations_up_to_the_page_limit() {
        // the fake never runs out of pages, so only the limit stops this
        let (youtube, log) = innertube("search.json").await;
        let link = "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLMC9KNkIncKtPzgY-5rmhvj7fax8fdxoj";
        let LoadResult::Playlist { name, selected, tracks, .. } = youtube.load(link).await.unwrap() else {
            panic!("not a playlist")
        };
        assert!(name.starts_with("Pop Music Playlist"));
        assert_eq!(tracks.len(), 20 * MAX_PLAYLIST_PAGES);
        assert_eq!(log.lock().unwrap().len(), MAX_PLAYLIST_PAGES);
        assert_eq!(log.lock().unwrap()[0].1["browseId"], "VLPLMC9KNkIncKtPzgY-5rmhvj7fax8fdxoj");
        assert_eq!(selected, -1);
    }

    #[tokio::test]
    async fn a_playlist_link_selects_the_video_it_points_at() {
        let (youtube, _) = innertube("search.json").await;
        let first = parse_playlist(&fixture("playlist.json")).unwrap().tracks.swap_remove(2);
        let link = format!("https://www.youtube.com/watch?v={}&list=PLabc", first.info.identifier);
        let LoadResult::Playlist { selected, .. } = youtube.load(&link).await.unwrap() else {
            panic!("not a playlist")
        };
        assert_eq!(selected, 2);
    }

    #[tokio::test]
    async fn a_mix_link_loads_the_mix_youtube_makes_for_that_video() {
        let (youtube, log) = innertube("search.json").await;
        for site in ["www", "music"] {
            let link = format!("https://{site}.youtube.com/watch?v=dQw4w9WgXcQ&list=RDdQw4w9WgXcQ");
            let Some(LoadResult::Playlist { name, selected, tracks, .. }) = youtube.load(&link).await else {
                panic!("{site}: not a playlist")
            };
            assert!(name.starts_with("Mix - Rick Astley"), "{name}");
            assert_eq!(tracks.len(), 25);
            assert_eq!((selected, tracks[0].info.identifier.as_str()), (0, "dQw4w9WgXcQ"));
            assert_eq!((tracks[0].info.author.as_str(), tracks[0].info.is_stream), ("Rick Astley", false));
            assert!(tracks.iter().all(|track| track.info.length > 60_000 && track.info.length < 3_600_000));
        }
        let log = log.lock().unwrap();
        let (route, body) = &log[0];
        assert_eq!(
            (*route, &body["videoId"], &body["playlistId"]),
            ("next", &json!("dQw4w9WgXcQ"), &json!("RDdQw4w9WgXcQ"))
        );
    }

    #[tokio::test]
    async fn a_video_youtube_makes_no_mix_for_is_loaded_alone() {
        let (youtube, _) = innertube("search.json").await;
        let link = "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=RDxxxxxxxxxxx";
        assert!(matches!(youtube.load(link).await, Some(LoadResult::Track(_))));
    }

    #[tokio::test]
    async fn unknown_answers_from_youtube_are_empty_or_an_error_never_a_panic() {
        let (youtube, log) = innertube("empty.json").await;
        // an ISRC search must not turn into some other song
        assert_eq!(youtube.load("ytsearch:\"x\"").await, Some(LoadResult::Empty));
        assert_eq!(log.lock().unwrap().len(), 1);
        for file in ["consent.html", "error.json"] {
            let (youtube, _) = innertube(file).await;
            let Some(LoadResult::Error(failure)) = youtube.load("ytsearch:x").await else {
                panic!("{file}: not an error")
            };
            assert_eq!(failure.severity, Severity::Suspicious);
            // errors aren't cached
            assert!(matches!(youtube.load("ytsearch:x").await, Some(LoadResult::Error(_))));
        }
    }

    #[tokio::test]
    async fn an_unreachable_youtube_is_an_error() {
        let youtube = YouTube::with_endpoints("http://127.0.0.1:1/api".into(), "http://127.0.0.1:1/music".into());
        let Some(LoadResult::Error(failure)) = youtube.load("ytsearch:x").await else { panic!("not an error") };
        assert_eq!(failure.severity, Severity::Suspicious);
    }

    #[tokio::test]
    async fn other_identifiers_are_left_to_other_sources() {
        let (youtube, log) = innertube("search.json").await;
        assert_eq!(youtube.load("scsearch:x").await, None);
        assert_eq!(youtube.load("https://example.com/a.mp3").await, None);
        assert!(log.lock().unwrap().is_empty());
    }

    // streams

    use crate::source::{Sources, tests::info, ytdlp::tests::script};
    use axum::{
        extract::{Path, Query},
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::SeqCst};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Stand {
        youtube: Arc<YouTube>,
        /// `("player", body)` and `("media", {"id": .., "range": ..})`, in order.
        log: Log,
        media_status: Arc<AtomicU16>,
        ytdlp_status: Arc<AtomicU16>,
        /// Refuse requests without a visitor token.
        bot_check: Arc<AtomicBool>,
        /// How many of the first visitor tokens are bad.
        distrusted: Arc<AtomicU16>,
    }

    impl Stand {
        fn count(&self, route: &str) -> usize {
            self.log.lock().unwrap().iter().filter(|(r, _)| *r == route).count()
        }
    }

    fn youtube_track(id: &str) -> TrackInfo {
        TrackInfo { identifier: id.into(), ..info("youtube") }
    }

    enum YtDlpIs {
        Missing,
        /// Exits with "Video unavailable".
        Failing,
        /// Returns `/media/from-ytdlp`, 7000 bytes.
        Working,
    }

    async fn stand(ytdlp: YtDlpIs) -> Stand {
        let log = Log::default();
        let media_status = Arc::new(AtomicU16::new(206));
        let ytdlp_status = Arc::new(AtomicU16::new(206));
        let bot_check = Arc::new(AtomicBool::new(false));
        let (distrusted, tokens) = (Arc::new(AtomicU16::new(0)), Arc::new(AtomicU16::new(0)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let player = {
            let (log, bot_check) = (log.clone(), bot_check.clone());
            post(move |Json(body): Json<Value>| async move {
                let visitor = body["context"]["client"]["visitorData"].clone();
                log.lock().unwrap().push(("player", body.clone()));
                // hand out V1, V2, ... like the bot check does
                let number = visitor.as_str().and_then(|v| v.strip_prefix('V')).and_then(|n| n.parse::<u16>().ok());
                let known = number.is_some_and(|number| (1..=tokens.load(SeqCst)).contains(&number));
                if bot_check.load(SeqCst) && !known {
                    return Json(json!({
                        "responseContext": {"visitorData": format!("V{}", tokens.fetch_add(1, SeqCst) + 1)},
                        "playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm you're not a bot"}
                    }));
                }
                let id = body["videoId"].as_str().unwrap().to_string();
                let expire = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 3600;
                Json(json!({
                    "responseContext": {"visitorData": "V1"},
                    "playabilityStatus": {"status": "OK"},
                    "videoDetails": {"videoId": id, "title": "t", "author": "a", "lengthSeconds": "100"},
                    "streamingData": {"adaptiveFormats": [
                        {"itag": 140, "mimeType": "audio/mp4", "bitrate": 130000, "contentLength": "4000",
                         "url": format!("http://{address}/media/low-{id}?expire={expire}")},
                        {"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 126000, "contentLength": "5000",
                         "url": format!("http://{address}/media/{id}?expire={expire}&v={}", visitor.as_str().unwrap_or("none"))},
                        {"itag": 399, "mimeType": "video/mp4", "bitrate": 9000000, "contentLength": "9",
                         "url": format!("http://{address}/media/video-{id}")}
                    ]}
                }))
            })
        };
        let media = {
            let (log, media_status, ytdlp_status) = (log.clone(), media_status.clone(), ytdlp_status.clone());
            let distrusted = distrusted.clone();
            get(
                move |Path(id): Path<String>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap| async move {
                    let range = headers.get("range").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                    let status = if id == "from-ytdlp" { ytdlp_status } else { media_status };
                    log.lock().unwrap().push(("media", json!({"id": id, "range": range})));
                    let token = query.get("v").and_then(|v| v.strip_prefix('V')).and_then(|n| n.parse::<u16>().ok());
                    if token.is_some_and(|token| token <= distrusted.load(SeqCst)) {
                        return (StatusCode::FORBIDDEN, "x");
                    }
                    (StatusCode::from_u16(status.load(SeqCst)).unwrap(), "x")
                },
            )
        };
        let app = Router::new().route("/api/player", player).route("/media/{id}", media);
        tokio::spawn(axum::serve(listener, app).into_future());

        let working = format!(
            r#"echo '{{"url": "http://{address}/media/from-ytdlp", "filesize": 7000, "http_headers": {{"User-Agent": "yt"}}}}'"#
        );
        let body = match ytdlp {
            YtDlpIs::Missing => None,
            YtDlpIs::Failing => Some("echo 'ERROR: Video unavailable' >&2; exit 1"),
            YtDlpIs::Working => Some(working.as_str()),
        };
        let ytdlp = match body {
            Some(body) => YtDlp::new(script(&format!("yt-{}", address.port()), body), None),
            None => YtDlp::new("/nonexistent/yt-dlp".into(), None),
        };
        let youtube = YouTube::with_endpoints(format!("http://{address}/api"), format!("http://{address}/music"));
        let youtube = Arc::new(youtube.with_fallback(ytdlp));
        Stand { youtube, log, media_status, ytdlp_status, bot_check, distrusted }
    }

    /// For debugging refused streams: requests the first, middle and last byte in several ways.
    /// `JADE_LIVE_IDS="id id" cargo test live_fast_path -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_fast_path_is_read_to_the_end_by_each_client() {
        let ids = std::env::var("JADE_LIVE_IDS").unwrap_or_else(|_| "jNQXAC9IVRw kJQP7kiw5Fk".into());
        let youtube = YouTube::new();
        let plain = reqwest::Client::builder().http1_only().build().unwrap();
        // start with a visitor token, like after a bot check
        if std::env::var("JADE_LIVE_VISITOR").is_ok() {
            let body = youtube.player("jNQXAC9IVRw").await.unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap();
            *lock(&youtube.visitor) = value["responseContext"]["visitorData"].as_str().map(str::to_string);
        }
        for id in ids.split_whitespace() {
            println!("visitor token held: {}", lock(&youtube.visitor).is_some());
            let stream = match youtube.player(id).await.and_then(|body| parse_player(&body)) {
                Ok(stream) => stream,
                Err(failure) => {
                    println!("{id}: no stream: {failure:?}");
                    continue;
                }
            };
            let length = stream.length.unwrap();
            let query = stream.url.split_once('?').map_or("", |(_, query)| query);
            let named = |key: &str| query.split('&').find(|pair| pair.starts_with(key)).unwrap_or("").to_string();
            println!("{id}: {length} bytes {} {} {}", named("itag="), named("c="), named("ip=").len());
            for (name, client, agent) in
                [("media", media_client(), true), ("http1", plain.clone(), true), ("no-ua", media_client(), false)]
            {
                let mut line = format!("  {name}:");
                for at in [0, length / 2, length - 1] {
                    let mut request = client.get(&stream.url).header("Range", format!("bytes={at}-{at}"));
                    if agent {
                        request = request.header("User-Agent", VISION_USER_AGENT);
                    }
                    match request.send().await {
                        Ok(response) => {
                            let (status, version) = (response.status().as_u16(), response.version());
                            let body = response.bytes().await.map(|body| body.len()).unwrap_or(0);
                            line += &format!(" {status}/{version:?}/{body}b");
                        }
                        Err(e) => line += &format!(" {e}"),
                    }
                }
                println!("{line}");
            }
            println!(
                "  servable: {:?}",
                youtube.servable(stream).await.map(|_| "yes").map_err(|failure| failure.cause)
            );
        }
    }

    /// `cargo test live_label -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_label_videos_are_found_whichever_token_comes_first() {
        let ids = std::env::var("JADE_LIVE_IDS").unwrap_or_else(|_| "bN4082nMtf8 53_HPbH64_M".into());
        let (mut served, mut asked) = (0, 0);
        for round in 1..=12 {
            let youtube = YouTube::new();
            for id in ids.split_whitespace() {
                let (started, first) = (Instant::now(), lock(&youtube.visitor).clone());
                let found = youtube.fast_stream(id).await;
                let changed = first.is_some() && first != *lock(&youtube.visitor);
                asked += 1;
                served += usize::from(found.is_ok());
                let said = found.map(|_| "served".to_string()).unwrap_or_else(|failure| failure.cause);
                println!("jade {round} {id}: {said} in {:?}, token replaced: {changed}", started.elapsed());
            }
        }
        println!("{served} of {asked} served");
        assert!(served * 10 >= asked * 9, "{served} of {asked}");
    }

    #[tokio::test]
    async fn a_visitor_token_whose_stream_is_refused_is_dropped_for_a_fresh_one() {
        let stand = stand(YtDlpIs::Missing).await;
        stand.bot_check.store(true, SeqCst);
        stand.distrusted.store(1, SeqCst);
        let stream = stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap();
        assert!(stream.url.ends_with("&v=V2"), "{}", stream.url);
        // without a token, with V1, without one, with V2
        assert_eq!(stand.count("player"), 4);

        // the good token is kept, so the next one takes a single request
        let next = stand.youtube.stream(&youtube_track("bbbbbbbbbbb")).await.unwrap();
        assert!(next.url.ends_with("&v=V2"), "{}", next.url);
        assert_eq!(stand.count("player"), 5);
    }

    #[tokio::test]
    async fn fresh_visitor_tokens_are_tried_only_so_often_before_yt_dlp() {
        let stand = stand(YtDlpIs::Working).await;
        stand.bot_check.store(true, SeqCst);
        stand.distrusted.store(u16::MAX, SeqCst);
        let stream = stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap();
        assert!(stream.url.ends_with("/media/from-ytdlp"), "{}", stream.url);
        // each token is fetched once and used once
        assert_eq!(stand.count("player"), 2 * (FRESH_VISITORS + 1));
    }

    #[tokio::test]
    async fn the_fast_path_picks_the_best_audio_and_asks_for_its_last_byte_before_handing_it_out() {
        let stand = stand(YtDlpIs::Missing).await;
        let stream = stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap();
        assert!(stream.url.contains("/media/aaaaaaaaaaa?expire="), "{}", stream.url);
        let left = stream.expires_at.duration_since(Instant::now()).as_secs();
        assert!((3590..=3600).contains(&left), "{left}");
        assert_eq!(stand.log.lock().unwrap()[1], ("media", json!({"id": "aaaaaaaaaaa", "range": "bytes=4999-4999"})));

        let next = stand.youtube.stream(&youtube_track("bbbbbbbbbbb")).await.unwrap();
        assert!(next.url.contains("/media/bbbbbbbbbbb"), "{}", next.url);
        assert_eq!((stand.count("player"), stand.count("media")), (2, 2));
    }

    #[tokio::test]
    async fn a_resolved_stream_is_cached_and_concurrent_resolves_share_one_request() {
        let stand = stand(YtDlpIs::Missing).await;
        let track = youtube_track("aaaaaaaaaaa");
        let (one, two) = tokio::join!(stand.youtube.stream(&track), stand.youtube.stream(&track));
        assert_eq!(one.unwrap(), two.unwrap());
        stand.youtube.stream(&track).await.unwrap();
        assert_eq!(stand.count("player"), 1);
    }

    #[tokio::test]
    async fn a_bot_check_is_answered_with_the_visitor_token_youtube_hands_out() {
        let stand = stand(YtDlpIs::Missing).await;
        stand.bot_check.store(true, SeqCst);
        stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap();
        {
            let log = stand.log.lock().unwrap();
            assert!(log[0].1["context"]["client"]["visitorData"].is_null());
            assert_eq!(log[1].1["context"]["client"]["visitorData"], "V1");
        }
        // the token is kept, so the next one takes a single request
        stand.youtube.stream(&youtube_track("bbbbbbbbbbb")).await.unwrap();
        assert_eq!(stand.count("player"), 3);
    }

    #[tokio::test]
    async fn a_stream_youtube_will_not_serve_to_the_end_falls_back_to_ytdlp() {
        let stand = stand(YtDlpIs::Working).await;
        stand.media_status.store(403, SeqCst);
        let stream = stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap();
        assert!(stream.url.ends_with("/media/from-ytdlp"), "{}", stream.url);
        assert_eq!(stream.length, Some(7000));
        // yt-dlp's URL gets checked too
        let last = stand.log.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last, ("media", json!({"id": "from-ytdlp", "range": "bytes=6999-6999"})));

        // the next track starts with the fast way again, once plus once per new token
        stand.youtube.stream(&youtube_track("bbbbbbbbbbb")).await.unwrap();
        assert_eq!(stand.count("player"), 2 * (FRESH_VISITORS + 1));
    }

    #[tokio::test]
    async fn a_stream_from_ytdlp_that_youtube_will_not_serve_is_a_failure_too() {
        let stand = stand(YtDlpIs::Working).await;
        stand.media_status.store(403, SeqCst);
        stand.ytdlp_status.store(403, SeqCst);
        let failure = stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap_err();
        assert_eq!((failure.severity, failure.message.as_str()), (Severity::Suspicious, "YouTube refused the stream"));
        assert!(failure.cause.contains("yt-dlp: HTTP 403"), "{failure:?}");
        assert!(stand.youtube.stream_again(&youtube_track("aaaaaaaaaaa")).await.is_err());
        assert_eq!(lock(&stand.youtube.streams).len(), 0);
    }

    #[tokio::test]
    async fn when_both_ways_fail_the_failure_names_both_causes() {
        let stand = stand(YtDlpIs::Failing).await;
        stand.media_status.store(403, SeqCst);
        let failure = stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap_err();
        assert_eq!(failure.severity, Severity::Suspicious);
        assert!(failure.cause.contains("403") && failure.cause.contains("Video unavailable"), "{failure:?}");
        // errors aren't cached
        assert!(stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.is_err());
    }

    #[tokio::test]
    async fn a_stale_visitor_token_is_replaced_by_the_one_youtube_offers() {
        let stand = stand(YtDlpIs::Missing).await;
        stand.bot_check.store(true, SeqCst);
        *lock(&stand.youtube.visitor) = Some("stale".into());
        stand.youtube.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap();
        assert_eq!(lock(&stand.youtube.visitor).as_deref(), Some("V1"));
    }

    #[tokio::test]
    async fn the_failure_keeps_the_fast_paths_message_and_adds_what_ytdlp_said() {
        let unreachable = YouTube::with_endpoints("http://127.0.0.1:1/api".into(), "http://127.0.0.1:1/music".into())
            .with_fallback(YtDlp::new("/nonexistent/yt-dlp".into(), None));
        let failure = unreachable.stream(&youtube_track("aaaaaaaaaaa")).await.unwrap_err();
        assert_eq!(failure.message, "YouTube could not be reached");
        assert!(failure.cause.contains("yt-dlp: "), "{failure:?}");
    }

    #[tokio::test]
    async fn a_track_with_a_malformed_id_never_reaches_youtube_or_ytdlp() {
        let stand = stand(YtDlpIs::Working).await;
        let failure = stand.youtube.stream(&youtube_track("x&list=PLabc")).await.unwrap_err();
        assert_eq!(failure.severity, Severity::Common);
        assert!(stand.log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_stream_refused_mid_play_is_resolved_again_by_ytdlp() {
        let stand = stand(YtDlpIs::Working).await;
        let track = youtube_track("aaaaaaaaaaa");
        assert!(stand.youtube.stream(&track).await.unwrap().url.contains("/media/aaaaaaaaaaa"));

        // passed our check but failed while playing
        let again = stand.youtube.stream_again(&track).await.unwrap();
        assert!(again.url.ends_with("/media/from-ytdlp"), "{}", again.url);
        assert_eq!(stand.youtube.stream(&track).await.unwrap(), again, "the new stream replaces the cached one");
        assert_eq!(stand.count("player"), 1, "the fast way is not asked again for this track");
    }

    #[tokio::test]
    async fn resolving_ahead_fills_the_cache_in_the_background() {
        let stand = stand(YtDlpIs::Missing).await;
        let track = youtube_track("aaaaaaaaaaa");
        Arc::new(Sources::new(vec![stand.youtube.clone() as Arc<dyn Source>])).resolve_ahead(&track);
        for _ in 0..200 {
            if lock(&stand.youtube.streams).len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(lock(&stand.youtube.streams).len(), 1);
        stand.youtube.stream(&track).await.unwrap();
        assert_eq!(stand.count("player"), 1);
    }

    #[test]
    fn the_player_fixture_gives_its_best_audio_stream() {
        let stream = parse_player(&fixture("player.json")).unwrap();
        assert!(stream.url.contains("itag=251"), "{}", stream.url);
        assert_eq!(stream.length, Some(4_605_080));
        assert!(stream.headers.iter().any(|(name, _)| name == "User-Agent"));
    }

    #[test]
    fn a_player_response_without_a_usable_stream_is_a_failure() {
        let refused = parse_player(&fixture("player-login-required.json")).unwrap_err();
        assert!(refused.message.contains("not a bot"), "{refused:?}");
        let ciphered = br#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[
            {"itag":251,"mimeType":"audio/webm","bitrate":1,"contentLength":"5","signatureCipher":"s=abc"}]}}"#;
        assert_eq!(parse_player(ciphered).unwrap_err().severity, Severity::Suspicious);
        assert!(parse_player(b"{}").is_err() && parse_player(&fixture("consent.html")).is_err());
    }

    #[test]
    fn a_dubbed_track_or_one_without_a_length_is_not_chosen() {
        let body = br#"{"playabilityStatus":{"status":"OK"},"streamingData":{"adaptiveFormats":[
            {"mimeType":"audio/webm","bitrate":160000,"contentLength":"9","url":"https://x/dub","audioTrack":{"audioIsDefault":false}},
            {"mimeType":"audio/webm","bitrate":130000,"contentLength":"7","url":"https://x/original","audioTrack":{"audioIsDefault":true}},
            {"mimeType":"video/mp4","bitrate":900000,"contentLength":"9","url":"https://x/video"},
            {"mimeType":"audio/mp4","bitrate":999000,"url":"https://x/no-length"},
            {"mimeType":"audio/mp4","bitrate":999000,"contentLength":"0","url":"https://x/empty"}]}}"#;
        let stream = parse_player(body).unwrap();
        assert_eq!((stream.url.as_str(), stream.length), ("https://x/original", Some(7)));
    }

    #[test]
    fn the_stream_cache_is_bounded_and_drops_streams_about_to_expire() {
        let mut cache = StreamCache::default();
        let lasting = |secs| Stream {
            url: "u".into(),
            headers: vec![],
            length: None,
            expires_at: Instant::now() + Duration::from_secs(secs),
            public_only: false,
        };
        for n in 0..STREAM_CACHE_LIMIT + 50 {
            cache.put(format!("{n}"), lasting(3600));
        }
        assert!(cache.len() <= STREAM_CACHE_LIMIT);
        cache.put("soon".into(), lasting(30));
        assert!(cache.get("soon").is_none(), "a stream with under a minute left is not handed out");
        cache.put("later".into(), lasting(120));
        assert!(cache.get("later").is_some());
    }

    #[test]
    fn the_search_cache_is_bounded() {
        let mut cache = SearchCache::default();
        for n in 0..SEARCH_CACHE_LIMIT + 50 {
            cache.put(format!("ytsearch:{n}"), LoadResult::Search(vec![]));
        }
        assert!(cache.len() <= SEARCH_CACHE_LIMIT);
        assert!(cache.get(&format!("ytsearch:{}", SEARCH_CACHE_LIMIT + 49)).is_some());
    }

    #[test]
    fn the_search_fixture_parses() {
        let tracks = parse_search(&fixture("search.json")).unwrap();
        assert!(tracks.len() >= 5, "{} tracks", tracks.len());
        well_formed(&tracks);
        assert!(tracks[0].info.title.contains("Never Gonna Give You Up"));
        assert_eq!(tracks[0].info.author, "Rick Astley");
        assert_eq!(tracks[0].info.length, 214_000);
    }

    #[test]
    fn the_music_search_fixture_parses() {
        let tracks = parse_music_search(&fixture("music-search.json")).unwrap();
        assert!(tracks.len() >= 5, "{} tracks", tracks.len());
        well_formed(&tracks);
        let first = &tracks[0].info;
        assert_eq!((first.title.as_str(), first.author.as_str()), ("Never Gonna Give You Up", "Rick Astley"));
        assert_eq!((first.identifier.as_str(), first.length), ("lYBUbBu4W08", 214_000));
    }

    #[test]
    fn the_playlist_fixture_parses_with_its_continuation() {
        let page = parse_playlist(&fixture("playlist.json")).unwrap();
        assert!(page.name.as_deref().unwrap().starts_with("Pop Music Playlist"));
        assert_eq!(page.tracks.len(), 20);
        well_formed(&page.tracks);
        assert!(page.continuation.is_some());

        let next = parse_playlist(&fixture("playlist-next.json")).unwrap();
        assert_eq!(next.tracks.len(), 20);
        well_formed(&next.tracks);
        assert_ne!(next.tracks[0].info.identifier, page.tracks[0].info.identifier);
        assert_ne!(next.continuation, page.continuation);
    }

    #[test]
    fn the_player_fixture_gives_the_track() {
        let track = parse_video(&fixture("player.json")).unwrap();
        well_formed(std::slice::from_ref(&track));
        assert_eq!(track.info.identifier, "kJQP7kiw5Fk");
        assert_eq!(track.info.author, "LuisFonsiVEVO");
        assert_eq!(track.info.length, 282_000);
    }

    #[test]
    fn an_unplayable_video_is_a_common_failure_with_youtubes_reason() {
        let body = br#"{"playabilityStatus":{"status":"ERROR","reason":"This video is unavailable"}}"#;
        let failure = parse_video(body).unwrap_err();
        assert_eq!(failure.message, "This video is unavailable");
        assert_eq!(failure.severity, Severity::Common);
    }

    #[test]
    fn an_empty_object_is_no_result() {
        let empty = fixture("empty.json");
        assert_eq!(parse_search(&empty).unwrap(), vec![]);
        assert_eq!(parse_music_search(&empty).unwrap(), vec![]);
        let page = parse_playlist(&empty).unwrap();
        assert!(page.tracks.is_empty() && page.name.is_none() && page.continuation.is_none());
        assert!(parse_video(&empty).is_err());
    }

    #[test]
    fn html_and_api_errors_are_failures_not_panics() {
        for name in ["consent.html", "error.json"] {
            let body = fixture(name);
            assert_eq!(parse_search(&body).unwrap_err().severity, Severity::Suspicious, "{name}");
            assert!(parse_music_search(&body).is_err(), "{name}");
            assert!(parse_playlist(&body).is_err(), "{name}");
            assert!(parse_video(&body).is_err(), "{name}");
        }
        assert_eq!(parse_search(&fixture("error.json")).unwrap_err().message, "The caller does not have permission");
    }

    #[test]
    fn wrongly_typed_fields_are_skipped_not_panics() {
        // every renderer, with every field the wrong type
        let body = br#"{"contents":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[
            {"compactVideoRenderer":{"videoId":7,"title":"x","lengthText":[]}},
            {"compactVideoRenderer":null}, 5, "x",
            {"compactVideoRenderer":{"videoId":"abcdefghijk","title":{"runs":[{"text":"ok"}]},
              "longBylineText":{"runs":[{"text":"me"}]},"lengthText":{"runs":[{"text":"1:00"}]}}}
        ]}}]}}}"#;
        let tracks = parse_search(body).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].info.title, "ok");
    }

    #[test]
    fn a_result_without_a_length_is_a_live_stream() {
        let body = br#"{"contents":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[
            {"compactVideoRenderer":{"videoId":"abcdefghijk","title":{"runs":[{"text":"live"}]},
              "longBylineText":{"runs":[{"text":"me"}]}}}
        ]}}]}}}"#;
        let info = &parse_search(body).unwrap()[0].info;
        assert!(info.is_stream && !info.is_seekable);
        assert_eq!(info.length, i64::MAX as u64);
    }

    #[test]
    fn duration_text() {
        assert_eq!(duration_ms("3:34"), Some(214_000));
        assert_eq!(duration_ms("1:02:03"), Some(3_723_000));
        assert_eq!(duration_ms("0:07"), Some(7_000));
        for bad in ["", "abc", "1:xx", ":", "1:2:3:4:5"] {
            assert_eq!(duration_ms(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn identifiers_are_recognised() {
        use Request::*;
        let video = |id: &str| Some(Video(id.to_string()));
        assert_eq!(classify("ytsearch:lo fi"), Some(Search("lo fi".into())));
        assert_eq!(classify("ytmsearch:lo fi"), Some(MusicSearch("lo fi".into())));
        assert_eq!(classify("https://www.youtube.com/watch?v=dQw4w9WgXcQ"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://youtube.com/watch?v=dQw4w9WgXcQ&t=10s"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://m.youtube.com/watch?v=dQw4w9WgXcQ"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://music.youtube.com/watch?v=dQw4w9WgXcQ"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://youtu.be/dQw4w9WgXcQ?si=abc"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://www.youtube.com/shorts/dQw4w9WgXcQ"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://www.youtube.com/live/dQw4w9WgXcQ"), video("dQw4w9WgXcQ"));
        assert_eq!(classify("https://www.youtube.com/embed/dQw4w9WgXcQ"), video("dQw4w9WgXcQ"));
        assert_eq!(
            classify("https://www.youtube.com/playlist?list=PLabc123"),
            Some(Playlist { id: "PLabc123".into(), selected: None })
        );
        assert_eq!(
            classify("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc123"),
            Some(Playlist { id: "PLabc123".into(), selected: Some("dQw4w9WgXcQ".into()) })
        );
        assert_eq!(
            classify("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ"),
            Some(Mix { id: "RDAMVMdQw4w9WgXcQ".into(), video: "dQw4w9WgXcQ".into() })
        );
    }

    #[test]
    fn everything_else_is_not_youtubes() {
        for other in [
            "lo fi",
            "scsearch:lo fi",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://notyoutube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ/../x",
            "https://www.youtube.com/@channel",
            "https://youtu.be/",
            "",
        ] {
            assert_eq!(classify(other), None, "{other:?}");
        }
    }

    #[test]
    fn what_expired_is_dropped_without_waiting_for_a_full_cache() {
        let youtube = YouTube::new();
        let good = crate::source::tests::stream("http://a.example/a");
        let old = Stream { expires_at: Instant::now(), ..good.clone() };
        lock(&youtube.streams).put("good".into(), good);
        lock(&youtube.streams).put("old".into(), old);
        lock(&youtube.searches).put("new".into(), LoadResult::Empty);
        if let Some(long_ago) = Instant::now().checked_sub(SEARCH_CACHE_FOR) {
            lock(&youtube.searches).0.insert("old".into(), (long_ago, LoadResult::Empty));
        }
        youtube.tidy();
        assert_eq!((lock(&youtube.streams).len(), lock(&youtube.searches).len()), (1, 1));
        assert!(lock(&youtube.streams).get("good").is_some());
    }
}
