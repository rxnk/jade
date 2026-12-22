//! Spotify metadata from the API its web player uses. Audio comes from the matching YouTube video.
//!
//! The official Web API returns 403 for most new apps, so there's no client id/secret option. The
//! token comes from a service like `spotify-tokener`, and the queries are the ones LavaSrc 4.8.3
//! sends.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::{StreamExt, stream};
use serde_json::{Value, json};

use crate::{
    source::{BoxFuture, Failure, LoadResult, Severity, Source, Stream},
    track::{Extra, Track, TrackInfo},
};

pub const SEARCH_LIMIT: usize = 10;
pub const PLAYLIST_PAGE: usize = 100;
pub const ALBUM_PAGE: usize = 50;
/// Same as LavaSrc: 600 tracks of a playlist, 300 of an album.
pub const MAX_PAGES: usize = 6;
/// ISRC lookups at once, and how long a load waits for them.
pub const ISRC_LOOKUPS: usize = 16;
pub const ISRC_BUDGET: Duration = Duration::from_secs(3);
pub const ISRC_CACHE_LIMIT: usize = 20_000;

const API: &str = "https://api-partner.spotify.com/pathfinder/v1/query";
const METADATA: &str = "https://spclient.wg.spotify.com/metadata/4/track/";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.178 Spotify/1.2.65.255 Safari/537.36";
const APP_VERSION: &str = "1.2.80.289.gd6b01cc3";

// persisted queries: operation name and hash
const SEARCH: (&str, &str) = ("searchDesktop", "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c");
const TRACK: (&str, &str) = ("getTrack", "612585ae06ba435ad26369870deaae23b5c8800a256cd8a57e08eddc25a37294");
const PLAYLIST: (&str, &str) = ("fetchPlaylist", "bb67e0af06e8d6f52b531f97468ee4acd44cd0f82b988e15c2ea47b1148efc77");
const ALBUM: (&str, &str) = ("getAlbum", "b9bfabef66ed756e5e13f68a942deb60bd4125ec1f1be8cc42769dc0259b4b10");
const ARTIST: (&str, &str) =
    ("queryArtistOverview", "35648a112beb1794e39ab931365f6ae4a8d45e65396d641eeda94e4003d41497");

pub struct Spotify {
    http: reqwest::Client,
    token_url: String,
    api: String,
    metadata: String,
    /// The token and when it expires.
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    /// ISRC by track id. Not part of the lists, so each one is an extra request.
    isrcs: Mutex<HashMap<String, String>>,
}

#[derive(Debug, PartialEq)]
pub enum Request {
    Search(String),
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
}

/// `None` if it isn't a Spotify link.
pub fn classify(identifier: &str) -> Option<Request> {
    if let Some(text) = identifier.strip_prefix("spsearch:") {
        return Some(text.trim().to_string()).filter(|query| !query.is_empty()).map(Request::Search);
    }
    let url = reqwest::Url::parse(identifier).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let host = url.host_str()?;
    if host.strip_prefix("www.").unwrap_or(host) != "open.spotify.com" {
        return None;
    }
    // skip over `intl-de` or `user/<name>`
    let segments: Vec<&str> = url.path().split('/').filter(|part| !part.is_empty()).collect();
    let at = segments.iter().take(4).position(|part| matches!(*part, "track" | "album" | "playlist" | "artist"))?;
    let id = segments.get(at + 1).filter(|id| id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric()))?;
    let id = id.to_string();
    Some(match segments[at] {
        "track" => Request::Track(id),
        "album" => Request::Album(id),
        "playlist" => Request::Playlist(id),
        _ => Request::Artist(id),
    })
}

/// Base 62 id to the hex form the metadata service uses.
pub fn hex_id(id: &str) -> Option<String> {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut number: u128 = 0;
    for byte in id.bytes() {
        let digit = DIGITS.iter().position(|d| *d == byte)? as u128;
        number = number.checked_mul(62)?.checked_add(digit)?;
    }
    Some(format!("{number:032x}"))
}

fn link(kind: &str, uri: &Value) -> Option<String> {
    let id = uri.as_str()?.strip_prefix("spotify:")?.strip_prefix(kind)?.strip_prefix(':')?;
    Some(format!("https://open.spotify.com/{kind}/{id}"))
}

fn largest(sources: &Value) -> Option<String> {
    let widest = sources.as_array()?.iter().max_by_key(|source| source["width"].as_u64().unwrap_or(0))?;
    widest["url"].as_str().map(str::to_string)
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

#[derive(Debug, Default)]
pub struct List {
    pub name: String,
    /// Set for albums, whose tracks don't name them.
    pub url: Option<String>,
    pub author: Option<String>,
    pub artwork: Option<String>,
    /// Tracks in the whole list, and entries on this page.
    pub total: usize,
    pub entries: usize,
    pub tracks: Vec<Track>,
}

/// Handles all the shapes the API returns. `album` fills in what album tracks leave out.
fn track(data: &Value, album: Option<&List>) -> Option<Track> {
    let id = data["uri"].as_str()?.strip_prefix("spotify:track:")?.to_string();
    let length = ["duration", "trackDuration"].iter().find_map(|key| data[*key]["totalMilliseconds"].as_u64());
    let listed = data["artists"]["items"].as_array().filter(|artists| !artists.is_empty());
    let artists: Vec<&Value> = match listed {
        Some(artists) => artists.iter().collect(),
        None => {
            ["firstArtist", "otherArtists"].iter().filter_map(|key| data[*key]["items"].as_array()).flatten().collect()
        }
    };
    let names: Vec<&str> = artists.iter().filter_map(|artist| artist["profile"]["name"].as_str()).collect();
    let of = &data["albumOfTrack"];
    let extra = Extra {
        album_name: text(&of["name"]).or_else(|| album.map(|album| album.name.clone())),
        album_url: link("album", &of["uri"]).or_else(|| album.and_then(|album| album.url.clone())),
        artist_url: artists.first().and_then(|artist| link("artist", &artist["uri"])),
        ..Extra::default()
    };
    Some(Track {
        info: TrackInfo {
            uri: Some(format!("https://open.spotify.com/track/{id}")),
            identifier: id,
            is_seekable: true,
            author: if names.is_empty() { "Unknown Artist".to_string() } else { names.join(", ") },
            length: length.unwrap_or(0),
            is_stream: false,
            position: 0,
            title: text(&data["name"]).unwrap_or_else(|| "Unknown Title".to_string()),
            artwork_url: largest(&of["coverArt"]["sources"]).or_else(|| album.and_then(|album| album.artwork.clone())),
            isrc: None,
            source_name: "spotify".to_string(),
        },
        details: extra.details(),
    })
}

pub fn parse_search(body: &Value) -> Vec<Track> {
    let items = body["data"]["searchV2"]["tracksV2"]["items"].as_array();
    items.into_iter().flatten().filter_map(|item| track(&item["item"]["data"], None)).collect()
}

pub fn parse_track(body: &Value) -> Option<Track> {
    track(&body["data"]["trackUnion"], None)
}

pub fn parse_album(body: &Value, url: &str) -> Option<List> {
    let album = &body["data"]["albumUnion"];
    let items = album["tracksV2"]["items"].as_array()?;
    let mut list = List {
        name: text(&album["name"])?,
        url: Some(url.to_string()),
        author: text(&album["artists"]["items"][0]["profile"]["name"]),
        artwork: largest(&album["coverArt"]["sources"]),
        total: album["tracksV2"]["totalCount"].as_u64().unwrap_or(0) as usize,
        entries: items.len(),
        tracks: Vec::new(),
    };
    list.tracks = items.iter().filter_map(|item| track(&item["track"], Some(&list))).collect();
    Some(list)
}

pub fn parse_playlist(body: &Value) -> Option<List> {
    let playlist = &body["data"]["playlistV2"];
    let items = playlist["content"]["items"].as_array()?;
    Some(List {
        name: text(&playlist["name"])?,
        url: None,
        author: text(&playlist["ownerV2"]["data"]["name"]),
        artwork: text(&playlist["images"]["items"][0]["sources"][0]["url"]),
        total: playlist["content"]["totalCount"].as_u64().unwrap_or(0) as usize,
        entries: items.len(),
        // skips episodes and local files
        tracks: items.iter().filter_map(|item| track(&item["itemV2"]["data"], None)).collect(),
    })
}

pub fn parse_artist(body: &Value) -> Option<List> {
    let artist = &body["data"]["artistUnion"];
    let items = artist["discography"]["topTracks"]["items"].as_array()?;
    let name = text(&artist["profile"]["name"])?;
    Some(List {
        name: format!("{name}'s Top Tracks"),
        url: None,
        author: Some(name),
        artwork: largest(&artist["visuals"]["avatarImage"]["sources"]),
        total: items.len(),
        entries: items.len(),
        tracks: items.iter().filter_map(|item| track(&item["track"], None)).collect(),
    })
}

fn unanswered(cause: impl ToString) -> Failure {
    Failure::new(Severity::Suspicious, "Spotify did not answer", cause.to_string())
}

impl Spotify {
    pub fn new(token_url: String) -> Spotify {
        Spotify::with_endpoints(token_url, API.to_string(), METADATA.to_string())
    }

    pub fn with_endpoints(token_url: String, api: String, metadata: String) -> Spotify {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        Spotify { http, token_url, api, metadata, token: tokio::sync::Mutex::new(None), isrcs: Mutex::default() }
    }

    pub async fn warm_up(&self) {
        let started = Instant::now();
        match self.token(None).await {
            Ok(_) => tracing::info!(ms = started.elapsed().as_millis() as u64, "spotify is ready"),
            Err(failure) => tracing::warn!(cause = failure.cause, "spotify token service did not answer at startup"),
        }
    }

    /// Fetches a new one when it's about to expire or `refused` is the one we have.
    async fn token(&self, refused: Option<&str>) -> Result<String, Failure> {
        let mut held = self.token.lock().await;
        if let Some((token, until)) = &*held
            && Instant::now() < *until
            && refused != Some(token.as_str())
        {
            return Ok(token.clone());
        }
        let response = self.http.get(&self.token_url).send().await.map_err(unanswered)?;
        let status = response.status();
        let body: Value = serde_json::from_slice(&response.bytes().await.map_err(unanswered)?).unwrap_or_default();
        let Some(token) = text(&body["accessToken"]) else {
            return Err(unanswered(format!("the token service answered HTTP {status} with no access token")));
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let left = body["accessTokenExpirationTimestampMs"].as_u64().map(|at| at.saturating_sub(now));
        // refresh a minute early, or every five minutes if we don't know the expiry
        let left = Duration::from_millis(left.unwrap_or(360_000)).saturating_sub(Duration::from_secs(60));
        tracing::debug!(valid_for_s = left.as_secs(), "spotify token fetched");
        *held = Some((token.clone(), Instant::now() + left));
        Ok(token)
    }

    async fn query(&self, (operation, hash): (&str, &str), variables: Value) -> Result<Value, Failure> {
        let body = json!({
            "variables": variables,
            "operationName": operation,
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash}},
        });
        let mut refused = None;
        loop {
            let token = self.token(refused.as_deref()).await?;
            let request = self
                .http
                .post(&self.api)
                .bearer_auth(&token)
                .header("Content-Type", "application/json")
                .header("Spotify-App-Version", APP_VERSION)
                .header("Referer", "https://open.spotify.com/")
                .body(body.to_string());
            let response = request.send().await.map_err(unanswered)?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && refused.is_none() {
                refused = Some(token);
                continue;
            }
            if !status.is_success() {
                return Err(unanswered(format!("HTTP {status} for {operation}")));
            }
            let bytes = response.bytes().await.map_err(unanswered)?;
            return serde_json::from_slice(&bytes).map_err(|error| unanswered(format!("{operation}: {error}")));
        }
    }

    /// Failures are ignored, the track is then matched by name.
    async fn isrc(&self, id: &str) {
        if crate::lock(&self.isrcs).contains_key(id) {
            return;
        }
        let (Some(hex), Ok(token)) = (hex_id(id), self.token(None).await) else { return };
        let url = format!("{}{hex}?market=from_token", self.metadata);
        let request = self.http.get(url).bearer_auth(token).header("Accept", "application/json");
        let Ok(response) = request.send().await else { return };
        let Ok(bytes) = response.bytes().await else { return };
        let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        let ids = body["external_id"].as_array();
        let found = ids.into_iter().flatten().find(|id| id["type"] == "isrc").and_then(|id| text(&id["id"]));
        if let Some(isrc) = found {
            let mut isrcs = crate::lock(&self.isrcs);
            if isrcs.len() >= ISRC_CACHE_LIMIT {
                // just clear it when full
                isrcs.clear();
            }
            isrcs.insert(id.to_string(), isrc);
        }
    }

    async fn with_isrcs(&self, mut tracks: Vec<Track>) -> Vec<Track> {
        let ids: Vec<String> = tracks.iter().map(|track| track.info.identifier.clone()).collect();
        let lookups = stream::iter(ids).for_each_concurrent(ISRC_LOOKUPS, |id| async move { self.isrc(&id).await });
        // whatever isn't back in time gets matched by name
        let _ = tokio::time::timeout(ISRC_BUDGET, lookups).await;
        let isrcs = crate::lock(&self.isrcs);
        for track in &mut tracks {
            track.info.isrc = isrcs.get(&track.info.identifier).cloned();
        }
        tracks
    }

    /// `page` fetches the entries from an offset on.
    async fn paged<'a, F>(&'a self, page: impl Fn(usize) -> F) -> Result<Option<List>, Failure>
    where
        F: Future<Output = Result<Option<List>, Failure>> + 'a,
    {
        let Some(mut list) = page(0).await? else { return Ok(None) };
        let mut offset = list.entries;
        for _ in 1..MAX_PAGES {
            if offset >= list.total {
                break;
            }
            let Some(next) = page(offset).await? else { break };
            if next.entries == 0 {
                break;
            }
            offset += next.entries;
            list.tracks.extend(next.tracks);
        }
        Ok(Some(list))
    }

    async fn find(&self, request: Request) -> Result<LoadResult, Failure> {
        let playlist = |kind: &str, url: String, list: List, tracks: Vec<Track>| LoadResult::Playlist {
            name: list.name,
            selected: -1,
            plugin_info: json!({
                "type": kind,
                "url": url,
                "artworkUrl": list.artwork,
                "author": list.author,
                "totalTracks": list.total.max(tracks.len()),
            }),
            tracks,
        };
        let (kind, url, list) = match request {
            Request::Search(query) => {
                let variables = json!({
                    "searchTerm": query,
                    "offset": 0,
                    "limit": SEARCH_LIMIT,
                    "numberOfTopResults": 5,
                    "includeAudiobooks": false,
                    "includeArtistHasConcertsField": false,
                    "includePreReleases": false,
                    "includeAuthors": false,
                });
                let tracks = parse_search(&self.query(SEARCH, variables).await?);
                return Ok(if tracks.is_empty() {
                    LoadResult::Empty
                } else {
                    LoadResult::Search(self.with_isrcs(tracks).await)
                });
            }
            Request::Track(id) => {
                let body = self.query(TRACK, json!({"uri": format!("spotify:track:{id}")})).await?;
                let Some(track) = parse_track(&body) else { return Ok(LoadResult::Empty) };
                return Ok(self.with_isrcs(vec![track]).await.pop().map_or(LoadResult::Empty, LoadResult::Track));
            }
            Request::Album(id) => {
                let url = format!("https://open.spotify.com/album/{id}");
                let page = |offset| {
                    let (id, url) = (id.clone(), url.clone());
                    async move {
                        let variables =
                            json!({"uri": format!("spotify:album:{id}"), "offset": offset, "limit": ALBUM_PAGE});
                        Ok(parse_album(&self.query(ALBUM, variables).await?, &url))
                    }
                };
                ("album", url.clone(), self.paged(page).await?)
            }
            Request::Playlist(id) => {
                let page = |offset| {
                    let id = id.clone();
                    async move {
                        let variables = json!({
                            "uri": format!("spotify:playlist:{id}"),
                            "offset": offset,
                            "limit": PLAYLIST_PAGE,
                            "enableWatchFeedEntrypoint": false,
                        });
                        Ok(parse_playlist(&self.query(PLAYLIST, variables).await?))
                    }
                };
                ("playlist", format!("https://open.spotify.com/playlist/{id}"), self.paged(page).await?)
            }
            Request::Artist(id) => {
                let variables =
                    json!({"uri": format!("spotify:artist:{id}"), "locale": "en", "includePrerelease": true});
                let list = parse_artist(&self.query(ARTIST, variables).await?);
                ("artist", format!("https://open.spotify.com/artist/{id}"), list)
            }
        };
        let Some(mut list) = list.filter(|list| !list.tracks.is_empty()) else { return Ok(LoadResult::Empty) };
        let tracks = self.with_isrcs(std::mem::take(&mut list.tracks)).await;
        Ok(playlist(kind, url, list, tracks))
    }
}

impl Source for Spotify {
    fn name(&self) -> &'static str {
        "spotify"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            let request = classify(identifier)?;
            Some(self.find(request).await.unwrap_or_else(|failure| {
                tracing::warn!(identifier, cause = failure.cause, "spotify did not answer");
                LoadResult::Error(failure)
            }))
        })
    }

    fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(async { Err(Failure::new(Severity::Fault, "A Spotify track has no stream of its own", "")) })
    }

    fn mirrored(&self, _: &TrackInfo) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track::{self, Extra};
    use axum::{
        Json, Router,
        extract::{Path, State},
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use std::sync::{Arc, Mutex};

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("tests/fixtures/spotify/{name}")).unwrap()
    }

    /// What was asked: `token`, `metadata`, or an operation with its variables.
    type Log = Arc<Mutex<Vec<(String, Value)>>>;

    /// Fake Spotify, with the same ISRC for every track.
    async fn web() -> (Spotify, Log) {
        let log = Log::default();
        let token = get(|State(log): State<Log>| async move {
            let mut log = log.lock().unwrap();
            log.push(("token".into(), Value::Null));
            let issued = log.iter().filter(|(what, _)| what == "token").count();
            let later = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
                + 3_600_000;
            Json(
                json!({"accessToken": format!("token-{issued}"), "accessTokenExpirationTimestampMs": later, "isAnonymous": true}),
            )
        });
        let query = post(|State(log): State<Log>, headers: HeaderMap, Json(body): Json<Value>| async move {
            let operation = body["operationName"].as_str().unwrap_or_default().to_string();
            let variables = body["variables"].clone();
            let bearer = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            log.lock().unwrap().push((operation.clone(), json!({"variables": variables, "bearer": bearer, "hash": body["extensions"]["persistedQuery"]["sha256Hash"]})));
            if variables["uri"] == "spotify:track:refuseOnce000000000000" && bearer == "Bearer token-1" {
                return (StatusCode::UNAUTHORIZED, String::new());
            }
            let file = match (operation.as_str(), variables["offset"].as_u64()) {
                ("searchDesktop", _) if variables["searchTerm"] == "nothing" => {
                    return (
                        StatusCode::OK,
                        r#"{"data":{"searchV2":{"tracksV2":{"items":[],"totalCount":0}}}}"#.to_string(),
                    );
                }
                ("searchDesktop", _) => "search.json",
                ("getTrack", _) if variables["uri"] == "spotify:track:gone0000000000000000000" => {
                    return (StatusCode::OK, r#"{"data":{"trackUnion":{"__typename":"NotFound"}}}"#.to_string());
                }
                ("getTrack", _) => "track.json",
                ("getAlbum", _) => "album.json",
                ("fetchPlaylist", Some(0)) => "playlist.json",
                ("fetchPlaylist", _) => "playlist-next.json",
                ("queryArtistOverview", _) => "artist.json",
                _ => return (StatusCode::BAD_REQUEST, String::new()),
            };
            (StatusCode::OK, fixture(file))
        });
        let metadata = get(|State(log): State<Log>, Path(gid): Path<String>| async move {
            log.lock().unwrap().push(("metadata".into(), json!(gid)));
            fixture("metadata.json")
        });
        let app = Router::new()
            .route("/token", token)
            .route("/query", query)
            .route("/metadata/{gid}", metadata)
            .with_state(log.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());
        let spotify = Spotify::with_endpoints(
            format!("http://{at}/token"),
            format!("http://{at}/query"),
            format!("http://{at}/metadata/"),
        );
        (spotify, log)
    }

    fn asked(log: &Log, what: &str) -> Vec<Value> {
        log.lock().unwrap().iter().filter(|(asked, _)| asked == what).map(|(_, value)| value.clone()).collect()
    }

    #[test]
    fn spotify_identifiers_are_told_apart() {
        use Request::*;
        let id = "4PTG3Z6ehGkBFwjybzWkR8";
        assert_eq!(classify("spsearch: rick astley "), Some(Search("rick astley".into())));
        assert_eq!(classify("spsearch:  "), None);
        assert_eq!(classify(&format!("https://open.spotify.com/track/{id}?si=abc")), Some(Track(id.into())));
        assert_eq!(classify(&format!("https://open.spotify.com/intl-de/track/{id}")), Some(Track(id.into())));
        assert_eq!(classify(&format!("http://www.open.spotify.com/album/{id}")), Some(Album(id.into())));
        assert_eq!(
            classify(&format!("https://open.spotify.com/user/someone/playlist/{id}")),
            Some(Playlist(id.into()))
        );
        assert_eq!(classify(&format!("https://open.spotify.com/artist/{id}/")), Some(Artist(id.into())));
        for other in [
            "ytsearch:rick",
            "https://open.spotify.com/show/4PTG3Z6ehGkBFwjybzWkR8",
            "https://open.spotify.com/track/",
            "https://open.spotify.com/track/bad id",
            "https://example.com/track/4PTG3Z6ehGkBFwjybzWkR8",
            "ftp://open.spotify.com/track/4PTG3Z6ehGkBFwjybzWkR8",
        ] {
            assert_eq!(classify(other), None, "{other}");
        }
    }

    #[test]
    fn a_spotify_id_becomes_the_hex_id_the_metadata_service_wants() {
        assert_eq!(hex_id("4PTG3Z6ehGkBFwjybzWkR8").as_deref(), Some("9eee45bc2afa4414a78eadd8bdde5b2e"));
        assert_eq!(hex_id("0000000000000000000001").as_deref(), Some("00000000000000000000000000000001"));
        assert_eq!(hex_id("000000000000000000000Z").as_deref(), Some("0000000000000000000000000000003d"));
        assert_eq!(hex_id("not base62!"), None);
        assert_eq!(hex_id("ZZZZZZZZZZZZZZZZZZZZZZZZZZ"), None, "too large for 128 bits");
    }

    #[tokio::test]
    async fn a_search_gives_the_tracks_lavalink_gives() {
        let (spotify, log) = web().await;
        let LoadResult::Search(tracks) = spotify.load("spsearch:never gonna give you up").await.unwrap() else {
            panic!("not a search result")
        };
        assert_eq!(tracks.len(), 3);
        // the exact string Lavalink made
        assert_eq!(track::encode(&tracks[0]), track::tests::SPOTIFY);
        assert!(tracks.iter().all(|t| t.info.source_name == "spotify" && t.info.is_seekable && !t.info.is_stream));

        let search = &asked(&log, "searchDesktop")[0];
        assert_eq!(search["variables"]["searchTerm"], "never gonna give you up");
        assert_eq!(search["variables"]["limit"], 10);
        assert_eq!(search["hash"], "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c");
        assert_eq!(search["bearer"], "Bearer token-1");
    }

    #[tokio::test]
    async fn a_track_link_is_one_track() {
        let (spotify, log) = web().await;
        let LoadResult::Track(found) =
            spotify.load("https://open.spotify.com/track/4PTG3Z6ehGkBFwjybzWkR8").await.unwrap()
        else {
            panic!("not a track")
        };
        assert_eq!(found.info.title, "Never Gonna Give You Up");
        assert_eq!(found.info.author, "Rick Astley");
        assert_eq!(found.info.length, 213_573);
        assert_eq!(found.info.uri.as_deref(), Some("https://open.spotify.com/track/4PTG3Z6ehGkBFwjybzWkR8"));
        assert_eq!(
            found.info.artwork_url.as_deref(),
            Some("https://i.scdn.co/image/ab67616d0000b27315ebbedaacef61af244262a8")
        );
        assert_eq!(found.info.isrc.as_deref(), Some("GBARL9300135"));
        let extra = Extra::read(&found.details).unwrap();
        assert_eq!(extra.album_name.as_deref(), Some("Whenever You Need Somebody"));
        assert_eq!(extra.album_url.as_deref(), Some("https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6"));
        assert_eq!(extra.artist_url.as_deref(), Some("https://open.spotify.com/artist/0gxyHStUsqpMadRV0Di1Qt"));
        assert_eq!(asked(&log, "getTrack")[0]["variables"], json!({"uri": "spotify:track:4PTG3Z6ehGkBFwjybzWkR8"}));
    }

    #[tokio::test]
    async fn an_album_link_is_a_playlist_that_says_what_it_is() {
        let (spotify, _) = web().await;
        let LoadResult::Playlist { name, selected, tracks, plugin_info } =
            spotify.load("https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6").await.unwrap()
        else {
            panic!("not a playlist")
        };
        assert_eq!((name.as_str(), selected, tracks.len()), ("Whenever You Need Somebody", -1, 3));
        // same as Lavalink, except that the fixture is cut to 3 tracks
        let lavalink = json!({"url": "https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6", "type": "album", "artworkUrl": "https://i.scdn.co/image/ab67616d0000b27315ebbedaacef61af244262a8", "totalTracks": 3, "author": "Rick Astley"});
        assert_eq!(plugin_info, lavalink);
        assert_eq!(
            tracks[0].info.artwork_url.as_deref(),
            Some("https://i.scdn.co/image/ab67616d0000b27315ebbedaacef61af244262a8")
        );
        let extra = Extra::read(&tracks[0].details).unwrap();
        assert_eq!(extra.album_name.as_deref(), Some("Whenever You Need Somebody"));
        assert_eq!(extra.album_url.as_deref(), Some("https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6"));
        assert!(tracks.iter().all(|t| t.info.isrc.is_some()));
    }

    #[tokio::test]
    async fn a_playlist_link_follows_its_pages() {
        let (spotify, log) = web().await;
        let LoadResult::Playlist { name, tracks, plugin_info, .. } =
            spotify.load("https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M").await.unwrap()
        else {
            panic!("not a playlist")
        };
        assert_eq!(name, "Today’s Top Hits");
        assert_eq!(tracks.len(), 5);
        assert_eq!(tracks[0].info.title, "Stop The Wedding!");
        assert_eq!(plugin_info["type"], "playlist");
        assert_eq!(plugin_info["author"], "Spotify");
        assert_eq!(plugin_info["totalTracks"], 5);
        assert_eq!(plugin_info["url"], "https://open.spotify.com/playlist/37i9dQZF1DXcBWIGoYBM5M");
        assert!(plugin_info["artworkUrl"].as_str().unwrap().starts_with("https://"));
        let offsets: Vec<_> =
            asked(&log, "fetchPlaylist").iter().map(|page| page["variables"]["offset"].clone()).collect();
        assert_eq!(offsets, [json!(0), json!(3)]);
    }

    #[tokio::test]
    async fn an_artist_link_is_the_artists_top_tracks() {
        let (spotify, _) = web().await;
        let LoadResult::Playlist { name, tracks, plugin_info, .. } =
            spotify.load("https://open.spotify.com/artist/0gxyHStUsqpMadRV0Di1Qt").await.unwrap()
        else {
            panic!("not a playlist")
        };
        assert_eq!(name, "Rick Astley's Top Tracks");
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].info.title, "Never Gonna Give You Up - 2022 Remaster");
        assert_eq!(plugin_info["type"], "artist");
        assert_eq!(plugin_info["author"], "Rick Astley");
        assert_eq!(plugin_info["artworkUrl"], "https://i.scdn.co/image/ab6761610000e5eb854861dff9a24a1ed3dfdc7d");
    }

    #[tokio::test]
    async fn the_token_and_each_isrc_are_asked_for_once() {
        let (spotify, log) = web().await;
        spotify.load("spsearch:never gonna give you up").await.unwrap();
        spotify.load("spsearch:never gonna give you up").await.unwrap();
        assert_eq!(asked(&log, "token").len(), 1);
        assert_eq!(asked(&log, "searchDesktop").len(), 2);
        assert_eq!(asked(&log, "metadata").len(), 3, "one lookup for each of the three tracks, none repeated");
    }

    #[tokio::test]
    async fn a_refused_token_is_replaced_once() {
        let (spotify, log) = web().await;
        let result = spotify.load("https://open.spotify.com/track/refuseOnce000000000000").await.unwrap();
        assert!(matches!(result, LoadResult::Track(_)), "{result:?}");
        assert_eq!(asked(&log, "token").len(), 2);
        let bearers: Vec<_> = asked(&log, "getTrack").iter().map(|q| q["bearer"].clone()).collect();
        assert_eq!(bearers, [json!("Bearer token-1"), json!("Bearer token-2")]);
    }

    #[tokio::test]
    async fn nothing_found_is_empty_and_an_unreachable_spotify_is_an_error() {
        let (spotify, _) = web().await;
        assert_eq!(spotify.load("spsearch:nothing").await, Some(LoadResult::Empty));
        assert_eq!(
            spotify.load("https://open.spotify.com/track/gone0000000000000000000").await,
            Some(LoadResult::Empty)
        );
        assert_eq!(spotify.load("ytsearch:x").await, None);

        let dead = Spotify::with_endpoints(
            "http://127.0.0.1:1/token".into(),
            "http://127.0.0.1:1/query".into(),
            "http://127.0.0.1:1/m/".into(),
        );
        let Some(LoadResult::Error(failure)) = dead.load("spsearch:x").await else { panic!("not an error") };
        assert_eq!(failure.severity, Severity::Suspicious);
        assert_eq!(failure.message, "Spotify did not answer");
    }

    #[tokio::test]
    async fn a_spotify_track_is_mirrored_and_has_no_stream_of_its_own() {
        let (spotify, _) = web().await;
        assert!(spotify.mirrored(&crate::source::tests::info("spotify")));
        assert_eq!(spotify.name(), "spotify");
        assert!(spotify.stream(&track::decode(track::tests::SPOTIFY).unwrap().info).await.is_err());
    }
}
