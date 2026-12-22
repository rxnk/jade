//! SoundCloud, through the API its own site uses.
//!
//! Identifiers match lavaplayer's, so stored tracks work both ways: `A:` plus the URL of an AAC
//! stream, or `E:` for an encrypted one. We can't decrypt those, so they're played from YouTube.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use reqwest::Url;
use serde_json::{Value, json};

use crate::{
    source::{BoxFuture, Failure, LoadResult, Severity, Source, Stream},
    track::{Track, TrackInfo},
};

pub const SEARCH_LIMIT: usize = 10;
pub const TRACKS_PER_REQUEST: usize = 50;
/// The signature lasts two hours, refresh after one.
pub const STREAM_LIFETIME: Duration = Duration::from_secs(3600);

const SITE: &str = "https://soundcloud.com/";
const API: &str = "https://api-v2.soundcloud.com/";
const SHORT: &str = "https://on.soundcloud.com";
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

pub struct SoundCloud {
    http: reqwest::Client,
    site: String,
    api: String,
    short: String,
    /// Scraped from the site.
    client_id: tokio::sync::Mutex<Option<String>>,
}

#[derive(Debug, PartialEq)]
pub enum Request {
    Search(String),
    /// A soundcloud.com page, without tracking parameters.
    Link(String),
    /// A share link's path on on.soundcloud.com.
    Short(String),
}

/// `None` if it isn't a SoundCloud link.
pub fn classify(identifier: &str) -> Option<Request> {
    if let Some(text) = identifier.strip_prefix("scsearch:") {
        return Some(text.trim().to_string()).filter(|query| !query.is_empty()).map(Request::Search);
    }
    let url = Url::parse(identifier).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let path = url.path().trim_end_matches('/');
    let request = match url.host_str()? {
        "soundcloud.com" | "www.soundcloud.com" | "m.soundcloud.com" => {
            Request::Link(format!("https://soundcloud.com{path}"))
        }
        "on.soundcloud.com" => Request::Short(path.to_string()),
        _ => return None,
    };
    (!path.is_empty()).then_some(request)
}

/// Finds the 32 characters after `client_id:` or `client_id=`.
pub fn client_id_in(script: &str) -> Option<&str> {
    script.match_indices("client_id").find_map(|(at, name)| {
        let rest = script[at + name.len()..].strip_prefix([':', '='])?;
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let end = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
        (end == 32).then(|| &rest[..32])
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

fn param(key: &str, value: &str) -> String {
    let query = Url::parse_with_params("http://x/", [(key, value)]).ok();
    query.and_then(|url| url.query().map(|query| query.replace('+', "%20"))).unwrap_or_default()
}

/// `None` if there's nothing to stream, or it's one of a set's id-only entries.
fn track(item: &Value) -> Option<Track> {
    let streams = item["media"]["transcodings"].as_array()?;
    let aac = |protocol: &str| {
        let fits = |stream: &&Value| {
            let format = &stream["format"];
            let is_mp4 = format["mime_type"].as_str().is_some_and(|mime| mime.starts_with("audio/mp4"));
            // snipped = 30 s preview
            format["protocol"] == protocol && is_mp4 && stream["snipped"] != true
        };
        streams.iter().find(fits).and_then(|stream| stream["url"].as_str())
    };
    let identifier = match (aac("hls"), aac("cbc-encrypted-hls")) {
        (Some(url), _) => format!("A:{url}"),
        (None, Some(url)) => format!("E:{url}"),
        (None, None) => return None,
    };
    Some(Track {
        info: TrackInfo {
            identifier,
            is_seekable: true,
            author: text(&item["user"]["username"]).unwrap_or_else(|| "Unknown Artist".to_string()),
            length: item["full_duration"].as_u64().or(item["duration"].as_u64()).unwrap_or(0),
            is_stream: false,
            position: 0,
            title: text(&item["title"])?,
            uri: text(&item["permalink_url"]),
            // the API gives a 100 px version
            artwork_url: text(&item["artwork_url"]).map(|url| url.replace("large.jpg", "original.jpg")),
            isrc: text(&item["publisher_metadata"]["isrc"]),
            source_name: "soundcloud".to_string(),
        },
        details: Vec::new(),
    })
}

fn unanswered(cause: impl ToString) -> Failure {
    Failure::new(Severity::Suspicious, "SoundCloud did not answer", cause.to_string())
}

impl SoundCloud {
    pub fn new() -> SoundCloud {
        SoundCloud::with_endpoints(SITE.to_string(), API.to_string())
    }

    /// Both need a trailing slash.
    pub fn with_endpoints(site: String, api: String) -> SoundCloud {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        SoundCloud { http, site, api, short: SHORT.to_string(), client_id: tokio::sync::Mutex::new(None) }
    }

    async fn page(&self, url: Url) -> Result<String, Failure> {
        let response = self.http.get(url).send().await.map_err(unanswered)?;
        let status = response.status();
        if !status.is_success() {
            return Err(unanswered(format!("HTTP {status} for the site")));
        }
        response.text().await.map_err(unanswered)
    }

    pub async fn warm_up(&self) {
        if let Err(failure) = self.client_id(None).await {
            tracing::warn!(cause = failure.cause, "soundcloud did not answer at startup");
        }
    }

    /// Scrapes a new one if `refused` is the one we have.
    async fn client_id(&self, refused: Option<&str>) -> Result<String, Failure> {
        let mut held = self.client_id.lock().await;
        if let Some(id) = &*held
            && refused != Some(id.as_str())
        {
            return Ok(id.clone());
        }
        let site = Url::parse(&self.site).map_err(unanswered)?;
        let page = self.page(site.clone()).await?;
        let scripts = page.split("src=\"").skip(1).filter_map(|rest| rest.split_once('"')).map(|(src, _)| src);
        let scripts: Vec<&str> = scripts.filter(|src| src.contains("/assets/") && src.ends_with(".js")).collect();
        // it's been in the last script for years, so start there
        for script in scripts.iter().rev() {
            let Ok(script) = site.join(script) else { continue };
            if let Some(id) = client_id_in(&self.page(script).await?) {
                tracing::info!("soundcloud client id read from the site");
                *held = Some(id.to_string());
                return Ok(id.to_string());
            }
        }
        Err(unanswered(format!("no client id in the site's {} scripts", scripts.len())))
    }

    /// `None` on a 404. The client id is added here.
    async fn get(&self, url: &str) -> Result<Option<Value>, Failure> {
        let mut refused = None;
        loop {
            let id = self.client_id(refused.as_deref()).await?;
            let with_id = format!("{url}{}client_id={id}", if url.contains('?') { '&' } else { '?' });
            let response = self.http.get(with_id).send().await.map_err(unanswered)?;
            let status = response.status();
            let is_refused = matches!(status, reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN);
            if is_refused && refused.is_none() {
                refused = Some(id);
                continue;
            }
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(unanswered(format!("HTTP {status}")));
            }
            let bytes = response.bytes().await.map_err(unanswered)?;
            return serde_json::from_slice(&bytes).map(Some).map_err(unanswered);
        }
    }

    /// The API only describes the first few tracks of a set, the rest are just ids.
    async fn set_tracks(&self, entries: &[Value]) -> Result<Vec<Track>, Failure> {
        let named: Vec<String> =
            entries.iter().filter(|entry| entry["title"].is_null()).map(|entry| entry["id"].to_string()).collect();
        let requests = named.chunks(TRACKS_PER_REQUEST).map(|ids| {
            let url = format!("{}tracks?{}", self.api, param("ids", &ids.join(",")));
            async move { self.get(&url).await }
        });
        let mut described: HashMap<u64, Value> = HashMap::new();
        for answer in join_all(requests).await {
            let tracks = answer?.and_then(|tracks| tracks.as_array().cloned()).unwrap_or_default();
            described.extend(tracks.into_iter().filter_map(|track| Some((track["id"].as_u64()?, track))));
        }
        let describe = |entry: &Value| entry["id"].as_u64().and_then(|id| described.get(&id)).and_then(track);
        Ok(entries.iter().filter_map(|entry| track(entry).or_else(|| describe(entry))).collect())
    }

    /// Resolves a share link without following it, so we never fetch anything outside soundcloud.com.
    async fn shared(&self, path: &str) -> Result<Option<String>, Failure> {
        let asking = reqwest::Client::builder().user_agent(USER_AGENT).redirect(reqwest::redirect::Policy::none());
        let asking = asking.timeout(Duration::from_secs(15)).build().map_err(unanswered)?;
        let answer = asking.get(format!("{}{path}", self.short)).send().await.map_err(unanswered)?;
        let leads_to = answer.headers().get("location").and_then(|value| value.to_str().ok());
        Ok(match leads_to.and_then(classify) {
            Some(Request::Link(link)) => Some(link),
            _ => None,
        })
    }

    async fn find(&self, request: Request) -> Result<LoadResult, Failure> {
        let link = match request {
            Request::Search(query) => {
                let url = format!("{}search/tracks?{}&limit={SEARCH_LIMIT}", self.api, param("q", &query));
                let found = self.get(&url).await?.unwrap_or_default();
                let tracks: Vec<Track> =
                    found["collection"].as_array().into_iter().flatten().filter_map(track).collect();
                return Ok(if tracks.is_empty() { LoadResult::Empty } else { LoadResult::Search(tracks) });
            }
            Request::Link(link) => link,
            Request::Short(path) => match self.shared(&path).await? {
                Some(link) => link,
                None => return Ok(LoadResult::Empty),
            },
        };
        let Some(found) = self.get(&format!("{}resolve?{}", self.api, param("url", &link))).await? else {
            return Ok(LoadResult::Empty);
        };
        Ok(match found["kind"].as_str() {
            Some("track") => track(&found).map_or(LoadResult::Empty, LoadResult::Track),
            Some("playlist") => {
                let tracks = self.set_tracks(found["tracks"].as_array().map_or(&[][..], Vec::as_slice)).await?;
                if tracks.is_empty() {
                    return Ok(LoadResult::Empty);
                }
                let name = text(&found["title"]).unwrap_or_else(|| "SoundCloud".to_string());
                LoadResult::Playlist { name, selected: -1, tracks, plugin_info: json!({}) }
            }
            // Lavalink doesn't load user pages either
            _ => LoadResult::Empty,
        })
    }
}

impl Source for SoundCloud {
    fn name(&self) -> &'static str {
        "soundcloud"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            let request = classify(identifier)?;
            Some(self.find(request).await.unwrap_or_else(|failure| {
                tracing::warn!(identifier, cause = failure.cause, "soundcloud did not answer");
                LoadResult::Error(failure)
            }))
        })
    }

    fn mirrored(&self, info: &TrackInfo) -> bool {
        info.identifier.starts_with("E:")
    }

    fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(async move {
            let not_playable =
                || Failure::new(Severity::Common, "This is not a SoundCloud track jade can play", &info.identifier);
            let lookup = match info.identifier.split_once(':') {
                Some(("A", lookup)) => lookup,
                Some(("E", _)) => {
                    let message = "This SoundCloud track is protected and cannot be played";
                    return Err(Failure::new(Severity::Common, message, &info.identifier));
                }
                _ => return Err(not_playable()),
            };
            // the URL comes from the client, so don't send our id anywhere else
            if !lookup.starts_with(&self.api) {
                return Err(not_playable());
            }
            let answer = self.get(lookup).await?;
            let url = answer.as_ref().and_then(|answer| text(&answer["url"]));
            let url = url.ok_or_else(|| {
                Failure::new(Severity::Suspicious, "SoundCloud has no stream for this track", &info.identifier)
            })?;
            Ok(Stream {
                url,
                headers: Vec::new(),
                length: None,
                expires_at: Instant::now() + STREAM_LIFETIME,
                public_only: false,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track;
    use axum::{
        Router,
        extract::{OriginalUri, State},
        http::StatusCode,
        routing::get,
    };
    use std::sync::{Arc, Mutex};

    const ID: &str = "abcdefghijklmnopqrstuvwxyz012345";
    const NEW_ID: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("tests/fixtures/soundcloud/{name}")).unwrap()
    }

    type Log = Arc<Mutex<Vec<String>>>;

    fn asked(log: &Log, start: &str) -> Vec<String> {
        log.lock().unwrap().iter().filter(|path| path.starts_with(start)).cloned().collect()
    }

    /// Fake SoundCloud. With `stale`, the first client id is refused and the site then shows a new one.
    async fn web(stale: bool) -> (SoundCloud, String, Log) {
        let log = Log::default();
        let serve = get(move |State(log): State<Log>, OriginalUri(uri): OriginalUri| async move {
            let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
            let scripts_read = log.lock().unwrap().iter().filter(|p| p.starts_with("/assets/2")).count();
            log.lock().unwrap().push(path.clone());
            let ok = |body: String| (StatusCode::OK, body);
            let id = if stale && scripts_read > 0 { NEW_ID } else { ID };
            if path.contains("client_id=") && !path.contains(&format!("client_id={}", if stale { NEW_ID } else { ID }))
            {
                return (StatusCode::UNAUTHORIZED, String::new());
            }
            match path.as_str() {
                "/" => ok(r#"<script src="https://example.invalid/other.js"></script><script crossorigin src="/assets/1-a.js"></script><script crossorigin src="/assets/2-b.js"></script>"#.into()),
                "/assets/1-a.js" => ok(r#"var a={client_id:"tooShort"},b="client_id";"#.into()),
                "/assets/2-b.js" => ok(format!(r#"x({{client_application_id:46941,client_id:"{id}",env:"production"}})"#)),
                p if p.starts_with("/search/tracks?q=nothing") => ok(r#"{"collection":[]}"#.into()),
                p if p.starts_with("/search/tracks?") => ok(fixture("search.json")),
                p if p.starts_with("/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fa%2Fsets%2Fb") => ok(fixture("set.json")),
                p if p.starts_with("/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fa%2Ftrack") => ok(fixture("track.json")),
                p if p.starts_with("/resolve?url=https%3A%2F%2Fsoundcloud.com%2Fa&") => ok(r#"{"kind":"user","id":1}"#.into()),
                p if p.starts_with("/tracks?ids=") => ok(fixture("tracks-by-id.json")),
                p if p.starts_with("/media/soundcloud:tracks:1/x/stream/hls?") => ok(r#"{"url":"https://playback.example/a/playlist.m3u8?Policy=p"}"#.into()),
                _ => (StatusCode::NOT_FOUND, "{}".into()),
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let short = get(|State(log): State<Log>, OriginalUri(uri): OriginalUri| async move {
            use axum::response::IntoResponse;
            log.lock().unwrap().push(uri.path().to_string());
            let target = match uri.path() {
                "/short/TRACK" => "https://soundcloud.com/a/track?ref=clipboard&si=1",
                "/short/ELSEWHERE" => "https://example.invalid/a/track",
                _ => return StatusCode::NOT_FOUND.into_response(),
            };
            (StatusCode::FOUND, [("Location", target)]).into_response()
        });
        let app = Router::new().route("/short/{code}", short).fallback(serve).with_state(log.clone());
        tokio::spawn(axum::serve(listener, app).into_future());
        (SoundCloud::with_endpoints(format!("{base}/"), format!("{base}/")), base, log)
    }

    #[tokio::test]
    async fn a_share_link_is_followed_to_the_track_it_stands_for() {
        let (mut soundcloud, base, log) = web(false).await;
        soundcloud.short = format!("{base}/short");
        assert_eq!(classify("https://on.soundcloud.com/TRACK"), Some(Request::Short("/TRACK".into())));
        assert_eq!(classify("https://on.soundcloud.com/"), None);
        let LoadResult::Track(found) = soundcloud.load("https://on.soundcloud.com/TRACK").await.unwrap() else {
            panic!("not a track")
        };
        let LoadResult::Track(direct) = soundcloud.load("https://soundcloud.com/a/track").await.unwrap() else {
            panic!("not a track")
        };
        assert_eq!(found, direct);
        assert!(log.lock().unwrap().iter().any(|path| path == "/short/TRACK"));
        // share links to other sites or to nowhere
        assert_eq!(soundcloud.load("https://on.soundcloud.com/ELSEWHERE").await, Some(LoadResult::Empty));
        assert_eq!(soundcloud.load("https://on.soundcloud.com/GONE").await, Some(LoadResult::Empty));
    }

    #[test]
    fn soundcloud_identifiers_are_told_apart() {
        use Request::*;
        assert_eq!(classify("scsearch: lofi beats "), Some(Search("lofi beats".into())));
        assert_eq!(classify("scsearch:"), None);
        let link = |url: &str| Some(Link(url.to_string()));
        assert_eq!(
            classify("https://soundcloud.com/a/track?si=abc&utm_source=x"),
            link("https://soundcloud.com/a/track")
        );
        assert_eq!(classify("http://www.soundcloud.com/a/sets/b"), link("https://soundcloud.com/a/sets/b"));
        assert_eq!(
            classify("https://m.soundcloud.com/a/track/s-SECRET"),
            link("https://soundcloud.com/a/track/s-SECRET")
        );
        for other in [
            "ytsearch:x",
            "https://soundcloud.com/",
            "https://api.soundcloud.com/tracks/1",
            "https://example.com/a/track",
            "soundcloud.com/a/track",
        ] {
            assert_eq!(classify(other), None, "{other}");
        }
    }

    #[test]
    fn the_client_id_is_found_in_a_script() {
        assert_eq!(client_id_in(&format!(r#"a,client_id:"{ID}",b"#)), Some(ID));
        assert_eq!(client_id_in(&format!("?client_id={ID}&x")), Some(ID));
        assert_eq!(client_id_in(r#"client_id:"short""#), None);
        assert_eq!(client_id_in(&format!(r#"client_id:"{ID}{ID}""#)), None, "longer than an id");
        assert_eq!(client_id_in("nothing here"), None);
    }

    #[tokio::test]
    async fn a_search_gives_the_tracks_lavalink_gives() {
        let (soundcloud, _, log) = web(false).await;
        let LoadResult::Search(tracks) = soundcloud.load("scsearch:lofi beats").await.unwrap() else {
            panic!("not a search result")
        };
        assert_eq!(tracks.len(), 4);
        // the exact strings Lavalink made: one normal track, one encrypted
        assert_eq!(track::encode(&tracks[0]), track::tests::SOUNDCLOUD);
        let stored = std::fs::read_to_string("tests/fixtures/tracks.txt").unwrap();
        assert_eq!(track::encode(&tracks[3]), stored.lines().last().unwrap());
        assert!(
            tracks[3].info.identifier.starts_with("E:")
                && tracks[3].info.identifier.ends_with("/stream/cbc-encrypted-hls")
        );
        // the second only has the lower quality, the third has an ISRC
        assert!(
            tracks[1]
                .info
                .identifier
                .starts_with("A:https://api-v2.soundcloud.com/media/soundcloud:tracks:1250206453/2d269b9f")
        );
        assert_eq!(tracks[2].info.isrc.as_deref(), Some("QT6Y22676396"));
        assert_eq!(asked(&log, "/search/"), [format!("/search/tracks?q=lofi%20beats&limit=10&client_id={ID}")]);
    }

    #[tokio::test]
    async fn a_track_link_is_one_track_and_a_set_link_is_a_playlist_in_the_sets_order() {
        let (soundcloud, _, log) = web(false).await;
        let LoadResult::Track(found) = soundcloud.load("https://soundcloud.com/a/track?si=1").await.unwrap() else {
            panic!("not a track")
        };
        assert_eq!(track::encode(&found), track::tests::SOUNDCLOUD);

        let LoadResult::Playlist { name, selected, tracks, plugin_info } =
            soundcloud.load("https://soundcloud.com/a/sets/b").await.unwrap()
        else {
            panic!("not a playlist")
        };
        assert_eq!(name, "Romantic Chill vibe Deep House Organic House Lofi Hip Hop");
        assert_eq!((selected, plugin_info), (-1, json!({})));
        // the id-only tracks end up in the right place
        let titles: Vec<&str> = tracks.iter().map(|t| t.info.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Welcome to Washington DC",
                "Tulum Ambient Deep House",
                "Stay for Love",
                "My Body Isn't Ready",
                "Move A Little Closer",
                "Memories of Midnight Drive"
            ]
        );
        assert_eq!(
            asked(&log, "/tracks?"),
            [format!("/tracks?ids=2428655025%2C2428145610%2C2428144032&client_id={ID}")]
        );
    }

    #[tokio::test]
    async fn a_playable_track_streams_from_the_playlist_soundcloud_names() {
        let (soundcloud, base, log) = web(false).await;
        let mut info = track::decode(track::tests::SOUNDCLOUD).unwrap().info;
        info.identifier = format!("A:{base}/media/soundcloud:tracks:1/x/stream/hls");
        let stream = soundcloud.stream(&info).await.unwrap();
        assert_eq!(stream.url, "https://playback.example/a/playlist.m3u8?Policy=p");
        assert_eq!((stream.length, stream.headers.len()), (None, 0));
        assert_eq!(asked(&log, "/media/"), [format!("/media/soundcloud:tracks:1/x/stream/hls?client_id={ID}")]);
    }

    #[tokio::test]
    async fn a_track_jade_cannot_play_says_why() {
        let (soundcloud, base, log) = web(false).await;
        let mut info = track::decode(track::tests::SOUNDCLOUD).unwrap().info;
        info.identifier = format!("E:{base}/media/soundcloud:tracks:1/x/stream/cbc-encrypted-hls");
        let failure = soundcloud.stream(&info).await.unwrap_err();
        assert_eq!(
            (failure.severity, failure.message.as_str()),
            (Severity::Common, "This SoundCloud track is protected and cannot be played")
        );

        for identifier in ["A:http://127.0.0.1:1/media/x/stream/hls", "A:not a url", "M:whatever", ""] {
            info.identifier = identifier.to_string();
            let failure = soundcloud.stream(&info).await.unwrap_err();
            assert_eq!(failure.message, "This is not a SoundCloud track jade can play", "{identifier}");
        }
        assert!(asked(&log, "/media/").is_empty());
    }

    #[tokio::test]
    async fn the_client_id_is_read_once_and_again_when_soundcloud_refuses_it() {
        let (soundcloud, _, log) = web(false).await;
        soundcloud.load("scsearch:a").await.unwrap();
        soundcloud.load("scsearch:b").await.unwrap();
        assert_eq!(asked(&log, "/assets/"), ["/assets/2-b.js"], "the last script, where the id is, once");

        let (soundcloud, _, log) = web(true).await;
        let result = soundcloud.load("scsearch:a").await.unwrap();
        assert!(matches!(result, LoadResult::Search(_)), "{result:?}");
        assert_eq!(asked(&log, "/search/").len(), 2);
        assert_eq!(asked(&log, "/assets/2").len(), 2);
    }

    #[tokio::test]
    async fn nothing_found_is_empty_and_an_unreachable_soundcloud_is_an_error() {
        let (soundcloud, _, _) = web(false).await;
        assert_eq!(soundcloud.load("scsearch:nothing").await, Some(LoadResult::Empty));
        assert_eq!(soundcloud.load("https://soundcloud.com/gone/track").await, Some(LoadResult::Empty));
        assert_eq!(soundcloud.load("https://soundcloud.com/a").await, Some(LoadResult::Empty), "a user's page");
        assert_eq!(soundcloud.load("ytsearch:x").await, None);
        let named = |id: &str| TrackInfo { identifier: id.into(), ..crate::source::tests::info("soundcloud") };
        assert!(!soundcloud.mirrored(&named("A:x")) && soundcloud.mirrored(&named("E:x")));
        assert_eq!(soundcloud.name(), "soundcloud");

        let dead = SoundCloud::with_endpoints("http://127.0.0.1:1/".into(), "http://127.0.0.1:1/".into());
        let Some(LoadResult::Error(failure)) = dead.load("scsearch:x").await else { panic!("not an error") };
        assert_eq!((failure.severity, failure.message.as_str()), (Severity::Suspicious, "SoundCloud did not answer"));
    }
}
