//! Deezer metadata from the public API (no key needed). Audio comes from the matching YouTube
//! video.

use std::time::Duration;

use reqwest::Url;
use serde_json::{Value, json};

use crate::{
    source::{BoxFuture, Failure, LoadResult, Severity, Source, Stream},
    track::{Extra, Track, TrackInfo},
};

const API: &str = "https://api.deezer.com/";
const SHORT: &str = "https://link.deezer.com/";
const SEARCH_LIMIT: usize = 25;
/// Deezer's maximum page size, and how many tracks we take in total.
const PAGE: usize = 1000;
const MAX_PAGES: usize = 3;

pub struct Deezer {
    http: reqwest::Client,
    api: String,
    short: String,
}

#[derive(Debug, PartialEq)]
enum Request {
    Search(String),
    Track(String),
    /// `album`, `playlist` or `artist`, and the id.
    List(&'static str, String),
    Short(String),
}

/// `None` if it isn't a Deezer link.
fn classify(identifier: &str) -> Option<Request> {
    if let Some(text) = identifier.strip_prefix("dzsearch:") {
        return Some(text.trim().to_string()).filter(|query| !query.is_empty()).map(Request::Search);
    }
    let url = Url::parse(identifier).ok().filter(|url| matches!(url.scheme(), "http" | "https"))?;
    let host = url.host_str()?;
    if host == "link.deezer.com" {
        return Some(url.path().trim_start_matches('/').to_string())
            .filter(|path| !path.is_empty())
            .map(Request::Short);
    }
    if host.strip_prefix("www.").unwrap_or(host) != "deezer.com" {
        return None;
    }
    // there can be a language in front: /en/track/3135556
    let segments: Vec<&str> = url.path().split('/').filter(|part| !part.is_empty()).collect();
    let [.., kind, id] = segments[..] else { return None };
    let id = Some(id).filter(|id| id.bytes().all(|b| b.is_ascii_digit()))?.to_string();
    Some(match kind {
        "track" => Request::Track(id),
        "album" => Request::List("album", id),
        "playlist" => Request::List("playlist", id),
        "artist" => Request::List("artist", id),
        _ => return None,
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

/// Tracks inside an album don't name it, so pass it in.
fn track(item: &Value, album: &Value) -> Option<Track> {
    let id = item["id"].as_u64()?;
    let album = if item["album"].is_object() { &item["album"] } else { album };
    let artist = &item["artist"];
    let extra = Extra {
        album_name: text(&album["title"]),
        album_url: album["id"].as_u64().map(|id| format!("https://www.deezer.com/album/{id}")),
        artist_url: artist["id"].as_u64().map(|id| format!("https://www.deezer.com/artist/{id}")),
        artist_artwork_url: text(&artist["picture_xl"]),
        preview_url: text(&item["preview"]),
        is_preview: false,
    };
    Some(Track {
        info: TrackInfo {
            identifier: id.to_string(),
            is_seekable: true,
            author: text(&artist["name"]).unwrap_or_else(|| "Unknown Artist".to_string()),
            length: item["duration"].as_u64().unwrap_or(0) * 1000,
            is_stream: false,
            position: 0,
            title: text(&item["title"])?,
            uri: Some(format!("https://www.deezer.com/track/{id}")),
            artwork_url: text(&album["cover_xl"]),
            isrc: text(&item["isrc"]),
            source_name: "deezer".to_string(),
        },
        details: extra.details(),
    })
}

fn unanswered(cause: impl ToString) -> Failure {
    Failure::new(Severity::Suspicious, "Deezer did not answer", cause.to_string())
}

impl Deezer {
    pub fn new() -> Deezer {
        Deezer::with_endpoints(API.to_string(), SHORT.to_string())
    }

    /// Both need a trailing slash.
    fn with_endpoints(api: String, short: String) -> Deezer {
        let http = reqwest::Client::builder()
            .user_agent(concat!("jade/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            // we only want to see where share links go, not follow them
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Deezer { http, api, short }
    }

    /// `None` if it doesn't exist. Deezer says that with a 200.
    async fn get(&self, path: &str) -> Result<Option<Value>, Failure> {
        let response = self.http.get(format!("{}{path}", self.api)).send().await.map_err(unanswered)?;
        let status = response.status();
        if !status.is_success() {
            return Err(unanswered(format!("HTTP {status}")));
        }
        let bytes = response.bytes().await.map_err(unanswered)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(unanswered)?;
        match value["error"]["code"].as_u64() {
            None => Ok(Some(value)),
            Some(800) => Ok(None),
            Some(code) => Err(unanswered(format!("error {code}: {}", value["error"]["message"]))),
        }
    }

    async fn list(&self, kind: &'static str, id: &str) -> Result<LoadResult, Failure> {
        let Some(about) = self.get(&format!("{kind}/{id}")).await? else { return Ok(LoadResult::Empty) };
        let (path, limit, pages) = match kind {
            "artist" => ("top", SEARCH_LIMIT, 1),
            _ => ("tracks", PAGE, MAX_PAGES),
        };
        let mut tracks = Vec::new();
        for page in 0..pages {
            let page = self.get(&format!("{kind}/{id}/{path}?limit={limit}&index={}", page * limit)).await?;
            let page = page.unwrap_or_default();
            tracks.extend(page["data"].as_array().into_iter().flatten().filter_map(|item| track(item, &about)));
            if page["next"].is_null() {
                break;
            }
        }
        if tracks.is_empty() {
            return Ok(LoadResult::Empty);
        }
        let name = text(&about["title"]).or_else(|| text(&about["name"])).unwrap_or_else(|| "Deezer".to_string());
        let (name, author) = match kind {
            "artist" => (format!("{name}'s Top Tracks"), Some(name)),
            "album" => (name, text(&about["artist"]["name"])),
            _ => (name, text(&about["creator"]["name"])),
        };
        let artwork = ["cover_xl", "picture_xl"].iter().find_map(|key| text(&about[*key]));
        let plugin_info = json!({
            "type": kind,
            "url": about["link"],
            "artworkUrl": artwork,
            "author": author,
            "totalTracks": tracks.len(),
        });
        Ok(LoadResult::Playlist { name, selected: -1, tracks, plugin_info })
    }

    /// Resolves a share link, if it stays on deezer.com.
    async fn shared(&self, path: &str) -> Result<Option<Request>, Failure> {
        let answer = self.http.get(format!("{}{path}", self.short)).send().await.map_err(unanswered)?;
        let leads_to = answer.headers().get("location").and_then(|value| value.to_str().ok());
        Ok(leads_to.and_then(classify).filter(|request| !matches!(request, Request::Short(_))))
    }

    async fn find(&self, request: Request) -> Result<LoadResult, Failure> {
        let request = match request {
            Request::Short(path) => match self.shared(&path).await? {
                Some(request) => request,
                None => return Ok(LoadResult::Empty),
            },
            request => request,
        };
        Ok(match request {
            Request::Search(query) => {
                let query = Url::parse_with_params("http://x/", [("q", &query)]).map_err(unanswered)?;
                let path = format!("search?{}&limit={SEARCH_LIMIT}", query.query().unwrap_or_default());
                let found = self.get(&path).await?.unwrap_or_default();
                let items = found["data"].as_array().into_iter().flatten();
                let tracks: Vec<Track> = items.filter_map(|item| track(item, &Value::Null)).collect();
                if tracks.is_empty() { LoadResult::Empty } else { LoadResult::Search(tracks) }
            }
            Request::Track(id) => {
                let found = self.get(&format!("track/{id}")).await?;
                found.and_then(|item| track(&item, &Value::Null)).map_or(LoadResult::Empty, LoadResult::Track)
            }
            Request::List(kind, id) => self.list(kind, &id).await?,
            Request::Short(_) => LoadResult::Empty,
        })
    }
}

impl Source for Deezer {
    fn name(&self) -> &'static str {
        "deezer"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            let request = classify(identifier)?;
            Some(self.find(request).await.unwrap_or_else(|failure| {
                tracing::warn!(identifier, cause = failure.cause, "deezer did not answer");
                LoadResult::Error(failure)
            }))
        })
    }

    fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(async { Err(Failure::new(Severity::Fault, "A Deezer track has no stream of its own", "")) })
    }

    fn mirrored(&self, _: &TrackInfo) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::Uri, response::Redirect, routing::get};

    #[test]
    fn links_and_searches_are_told_apart() {
        let track = Some(Request::Track("3135556".into()));
        assert_eq!(classify("https://www.deezer.com/track/3135556"), track);
        assert_eq!(classify("https://deezer.com/en/track/3135556?utm_source=x"), track);
        assert_eq!(classify("https://www.deezer.com/fr/album/302127"), Some(Request::List("album", "302127".into())));
        assert_eq!(classify("https://link.deezer.com/s/abc"), Some(Request::Short("s/abc".into())));
        assert_eq!(classify("dzsearch: one more time "), Some(Request::Search("one more time".into())));
        for other in ["dzsearch: ", "https://deezer.com.evil.example/track/1", "https://www.deezer.com/track/x", "one"]
        {
            assert_eq!(classify(other), None, "{other}");
        }
    }

    /// Trimmed copies of real responses.
    async fn answer(uri: Uri) -> Json<Value> {
        let song = |id: u64| {
            json!({"id": id, "title": "One More Time", "isrc": "GBDUW0000053", "duration": 320, "preview": "",
                "artist": {"id": 27, "name": "Daft Punk"}})
        };
        let album = json!({"id": 302127, "title": "Discovery", "cover_xl": "https://img.example/1.jpg",
            "link": "https://www.deezer.com/album/302127", "artist": {"name": "Daft Punk"}});
        let mut with_album = song(3135553);
        with_album["album"] = album.clone();
        Json(match uri.path() {
            "/track/3135553" => with_album,
            "/search" if uri.query() == Some("q=one+more&limit=25") => json!({"data": [with_album]}),
            "/search" => json!({"data": []}),
            "/album/302127" => album,
            "/album/302127/tracks" if uri.query() == Some("limit=1000&index=0") => {
                json!({"data": [song(1)], "next": "more"})
            }
            "/album/302127/tracks" => json!({"data": [song(2)]}),
            _ => json!({"error": {"code": 800, "message": "no data"}}),
        })
    }

    async fn deezer() -> Deezer {
        let to = "https://www.deezer.com/track/3135553?utm=1";
        let app = Router::new().route("/s/abc", get(move || async move { Redirect::to(to) })).fallback(answer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        Deezer::with_endpoints(base.clone(), base)
    }

    #[tokio::test]
    async fn a_track_is_loaded_by_its_link_its_share_link_and_a_search() {
        let deezer = deezer().await;
        let Some(LoadResult::Track(track)) = deezer.load("https://www.deezer.com/track/3135553").await else {
            panic!()
        };
        assert_eq!((track.info.title.as_str(), track.info.author.as_str()), ("One More Time", "Daft Punk"));
        assert_eq!((track.info.length, track.info.isrc.as_deref()), (320_000, Some("GBDUW0000053")));
        assert_eq!(Extra::read(&track.details).unwrap().album_name.as_deref(), Some("Discovery"));
        assert_eq!(deezer.load("https://link.deezer.com/s/abc").await, Some(LoadResult::Track(track.clone())));
        assert_eq!(deezer.load("dzsearch:one more").await, Some(LoadResult::Search(vec![track.clone()])));
        assert!(deezer.mirrored(&track.info));
    }

    #[tokio::test]
    async fn an_album_is_read_to_its_last_page_and_its_tracks_name_it() {
        let Some(LoadResult::Playlist { name, tracks, plugin_info, .. }) =
            deezer().await.load("https://www.deezer.com/album/302127").await
        else {
            panic!()
        };
        assert_eq!((name.as_str(), tracks.len()), ("Discovery", 2));
        assert_eq!(tracks[1].info.artwork_url.as_deref(), Some("https://img.example/1.jpg"));
        assert_eq!(plugin_info["author"], "Daft Punk");
    }

    #[tokio::test]
    async fn nothing_found_is_empty_and_an_unreachable_deezer_is_an_error() {
        let there = deezer().await;
        for nothing in ["https://www.deezer.com/track/9", "https://www.deezer.com/album/9", "dzsearch:zzz"] {
            assert_eq!(there.load(nothing).await, Some(LoadResult::Empty), "{nothing}");
        }
        let gone = Deezer::with_endpoints("http://127.0.0.1:1/".into(), "http://127.0.0.1:1/".into());
        assert!(matches!(gone.load("dzsearch:x").await, Some(LoadResult::Error(_))));
    }
}
