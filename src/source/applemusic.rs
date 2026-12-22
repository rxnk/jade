//! Apple Music metadata from the catalog API. Audio comes from the matching YouTube video.
//!
//! The developer token is taken from Apple's web player, same as LavaSrc does. It lasts about ten
//! weeks.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use crate::{
    source::{BoxFuture, Failure, LoadResult, Severity, Source, Stream},
    track::{Extra, Track, TrackInfo},
};

pub const SEARCH_LIMIT: usize = 25;
pub const PAGE: usize = 300;
/// Same as LavaSrc.
pub const MAX_PAGES: usize = 6;
/// Storefront for searches and links without a country.
pub const COUNTRY: &str = "us";

const WEB_PLAYER: &str = "https://music.apple.com";
const API: &str = "https://api.music.apple.com/v1/catalog/";
const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

struct Token {
    bearer: String,
    origin: String,
    until: Instant,
}

pub struct AppleMusic {
    http: reqwest::Client,
    web_player: String,
    api: String,
    token: tokio::sync::Mutex<Option<Token>>,
}

/// Country and id.
#[derive(Debug, PartialEq)]
pub enum Request {
    Search(String),
    Song(String, String),
    Album(String, String),
    Playlist(String, String),
    Artist(String, String),
}

/// `None` if it isn't an Apple Music link.
pub fn classify(identifier: &str) -> Option<Request> {
    if let Some(text) = identifier.strip_prefix("amsearch:") {
        return Some(text.trim().to_string()).filter(|query| !query.is_empty()).map(Request::Search);
    }
    let url = reqwest::Url::parse(identifier).ok().filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let host = url.host_str()?;
    if host.strip_prefix("www.").unwrap_or(host) != "music.apple.com" {
        return None;
    }
    let mut segments: Vec<&str> = url.path().split('/').filter(|part| !part.is_empty()).collect();
    let country = match segments.first() {
        Some(first) if first.len() == 2 && first.bytes().all(|b| b.is_ascii_alphabetic()) => {
            segments.remove(0).to_lowercase()
        }
        _ => COUNTRY.to_string(),
    };
    // kind, optional name, id
    let (kind, id) = match segments[..] {
        [kind, id] | [kind, _, id] => (kind, id),
        _ => return None,
    };
    let is_id = |id: &str| {
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    };
    let id = Some(id).filter(|id| is_id(id))?.to_string();
    // song links are album links with `?i=`
    let song =
        url.query_pairs().find(|(key, _)| key == "i").map(|(_, value)| value.into_owned()).filter(|id| is_id(id));
    Some(match (kind, song) {
        ("song", _) => Request::Song(country, id),
        ("album", Some(song)) => Request::Song(country, song),
        ("album", None) => Request::Album(country, id),
        ("playlist", _) => Request::Playlist(country, id),
        ("artist", _) => Request::Artist(country, id),
        _ => return None,
    })
}

pub fn script_in(page: &str) -> Option<&str> {
    let start = page.find("/assets/index")?;
    let path = &page[start..];
    let path = &path[..path.find('"')?];
    path.ends_with(".js").then_some(path)
}

/// The token, its origin, and how long it's still valid.
pub fn token_in(script: &str) -> Option<(String, String, Duration)> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let is_token_byte = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    script.split(|c: char| !is_token_byte(c)).filter(|word| word.starts_with("ey")).find_map(|word| {
        let parts: Vec<&str> = word.split('.').collect();
        let [_, claims, signature] = parts[..] else { return None };
        let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).ok()?).ok()?;
        let left = claims["exp"].as_u64()?.checked_sub(now).filter(|left| *left > 0 && !signature.is_empty())?;
        let origin = claims["root_https_origin"][0].as_str().unwrap_or("apple.com");
        Some((word.to_string(), origin.to_string(), Duration::from_secs(left)))
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

fn artwork(artwork: &Value) -> Option<String> {
    let (width, height) = (artwork["width"].as_u64()?, artwork["height"].as_u64()?);
    Some(artwork["url"].as_str()?.replace("{w}", &width.to_string()).replace("{h}", &height.to_string()))
}

fn song(item: &Value) -> Option<Track> {
    let attributes = &item["attributes"];
    let url = text(&attributes["url"])?;
    // for collaborations this isn't an artist page
    let artist_url = text(&attributes["artistUrl"]).filter(|url| !url.contains("/WebObjects/MZStore.woa/"));
    let extra = Extra {
        album_name: text(&attributes["albumName"]),
        // drop the `?i=` to get the album
        album_url: url.split_once('?').map(|(album, _)| album.to_string()),
        artist_url,
        ..Extra::default()
    };
    Some(Track {
        info: TrackInfo {
            identifier: text(&item["id"])?,
            is_seekable: true,
            author: text(&attributes["artistName"]).unwrap_or_else(|| "Unknown Artist".to_string()),
            length: attributes["durationInMillis"].as_u64().unwrap_or(0),
            is_stream: false,
            position: 0,
            title: text(&attributes["name"])?,
            uri: Some(url),
            artwork_url: artwork(&attributes["artwork"]),
            isrc: text(&attributes["isrc"]),
            source_name: "applemusic".to_string(),
        },
        details: extra.details(),
    })
}

fn songs(list: &Value) -> Vec<Track> {
    list["data"].as_array().into_iter().flatten().filter_map(song).collect()
}

fn unanswered(cause: impl ToString) -> Failure {
    Failure::new(Severity::Suspicious, "Apple Music did not answer", cause.to_string())
}

impl AppleMusic {
    pub fn new() -> AppleMusic {
        AppleMusic::with_endpoints(WEB_PLAYER.to_string(), API.to_string())
    }

    pub fn with_endpoints(web_player: String, api: String) -> AppleMusic {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        AppleMusic { http, web_player, api, token: tokio::sync::Mutex::new(None) }
    }

    async fn page(&self, url: String) -> Result<String, Failure> {
        let response = self.http.get(&url).send().await.map_err(unanswered)?;
        let status = response.status();
        if !status.is_success() {
            return Err(unanswered(format!("HTTP {status} for the web player")));
        }
        response.text().await.map_err(unanswered)
    }

    pub async fn warm_up(&self) {
        if let Err(failure) = self.token(None).await {
            tracing::warn!(cause = failure.cause, "apple music's web player did not answer at startup");
        }
    }

    /// Fetches a new one when it expired or `refused` is the one we have.
    async fn token(&self, refused: Option<&str>) -> Result<(String, String), Failure> {
        let mut held = self.token.lock().await;
        if let Some(token) = &*held
            && Instant::now() < token.until
            && refused != Some(token.bearer.as_str())
        {
            return Ok((token.bearer.clone(), token.origin.clone()));
        }
        // a few MB, but only every ten weeks or after a restart
        let page = self.page(self.web_player.clone()).await?;
        let script = script_in(&page).ok_or_else(|| unanswered("the web player's page names no script"))?;
        let script = self.page(format!("{}{script}", self.web_player)).await?;
        let (bearer, origin, left) =
            token_in(&script).ok_or_else(|| unanswered("the web player's script holds no token"))?;
        tracing::info!(valid_for_days = left.as_secs() / 86_400, "apple music token read from the web player");
        let until = Instant::now() + left.saturating_sub(Duration::from_secs(60));
        *held = Some(Token { bearer: bearer.clone(), origin: origin.clone(), until });
        Ok((bearer, origin))
    }

    /// `None` on a 404.
    async fn get(&self, path: String) -> Result<Option<Value>, Failure> {
        let mut refused = None;
        loop {
            let (bearer, origin) = self.token(refused.as_deref()).await?;
            let request = self.http.get(format!("{}{path}", self.api)).bearer_auth(&bearer);
            let response = request.header("Origin", format!("https://{origin}")).send().await.map_err(unanswered)?;
            let status = response.status();
            if status == reqwest::StatusCode::UNAUTHORIZED && refused.is_none() {
                refused = Some(bearer);
                continue;
            }
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(unanswered(format!("HTTP {status} for {path}")));
            }
            let bytes = response.bytes().await.map_err(unanswered)?;
            return serde_json::from_slice(&bytes).map(Some).map_err(|error| unanswered(format!("{path}: {error}")));
        }
    }

    /// `path` ends where the offset goes.
    async fn pages(&self, path: String, extend: &str) -> Result<Vec<Track>, Failure> {
        let mut tracks = Vec::new();
        let mut offset = 0;
        for _ in 0..MAX_PAGES {
            let Some(page) = self.get(format!("{path}?limit={PAGE}&offset={offset}{extend}")).await? else { break };
            let entries = page["data"].as_array().map_or(0, Vec::len);
            tracks.extend(songs(&page));
            offset += entries;
            if entries == 0 || page["next"].as_str().is_none() {
                break;
            }
        }
        Ok(tracks)
    }

    async fn find(&self, request: Request) -> Result<LoadResult, Failure> {
        let (kind, about, tracks) = match request {
            Request::Search(query) => {
                let term: String = reqwest::Url::parse_with_params("http://x/", [("term", &query)])
                    .map(|url| url.query().unwrap_or_default().replace('+', "%20"))
                    .unwrap_or_default();
                let found = self.get(format!("{COUNTRY}/search?{term}&limit={SEARCH_LIMIT}&extend=artistUrl")).await?;
                let tracks = found.map(|found| songs(&found["results"]["songs"])).unwrap_or_default();
                return Ok(if tracks.is_empty() { LoadResult::Empty } else { LoadResult::Search(tracks) });
            }
            Request::Song(country, id) => {
                let found = self.get(format!("{country}/songs/{id}?extend=artistUrl")).await?;
                let track = found.and_then(|found| songs(&found).into_iter().next());
                return Ok(track.map_or(LoadResult::Empty, LoadResult::Track));
            }
            Request::Album(country, id) => {
                let (about, tracks) = tokio::join!(
                    self.get(format!("{country}/albums/{id}?extend=artistUrl")),
                    self.pages(format!("{country}/albums/{id}/tracks"), "")
                );
                ("album", about?, tracks?)
            }
            Request::Playlist(country, id) => {
                let (about, tracks) = tokio::join!(
                    self.get(format!("{country}/playlists/{id}")),
                    self.pages(format!("{country}/playlists/{id}/tracks"), "&extend=artistUrl")
                );
                ("playlist", about?, tracks?)
            }
            Request::Artist(country, id) => {
                let (about, top) = tokio::join!(
                    self.get(format!("{country}/artists/{id}")),
                    self.get(format!("{country}/artists/{id}/view/top-songs"))
                );
                ("artist", about?, top?.map(|top| songs(&top)).unwrap_or_default())
            }
        };
        let Some(about) = about.filter(|_| !tracks.is_empty()) else { return Ok(LoadResult::Empty) };
        let attributes = &about["data"][0]["attributes"];
        let name = text(&attributes["name"]).unwrap_or_else(|| "Apple Music".to_string());
        let (name, author) = match kind {
            "artist" => (format!("{name}'s Top Tracks"), Some(name)),
            "album" => (name, text(&attributes["artistName"])),
            _ => (name, text(&attributes["curatorName"])),
        };
        let plugin_info = json!({
            "type": kind,
            "url": attributes["url"],
            "artworkUrl": artwork(&attributes["artwork"]),
            "author": author,
            "totalTracks": tracks.len(),
        });
        Ok(LoadResult::Playlist { name, selected: -1, tracks, plugin_info })
    }
}

impl Source for AppleMusic {
    fn name(&self) -> &'static str {
        "applemusic"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            let request = classify(identifier)?;
            Some(self.find(request).await.unwrap_or_else(|failure| {
                tracing::warn!(identifier, cause = failure.cause, "apple music did not answer");
                LoadResult::Error(failure)
            }))
        })
    }

    fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(async { Err(Failure::new(Severity::Fault, "An Apple Music track has no stream of its own", "")) })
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
        Router,
        extract::{OriginalUri, State},
        http::{HeaderMap, StatusCode},
        routing::get,
    };
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use std::sync::{Arc, Mutex};

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("tests/fixtures/applemusic/{name}")).unwrap()
    }

    fn jwt(expires_in: i64) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let claims = json!({"iss": "x", "iat": now, "exp": now + expires_in, "root_https_origin": ["apple.com"]});
        format!("eyJhbGciOiJFUzI1NiJ9.{}.c2lnbmF0dXJl", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    /// Every path asked, with the token and origin.
    type Log = Arc<Mutex<Vec<(String, String, String)>>>;

    fn asked(log: &Log, start: &str) -> Vec<String> {
        log.lock().unwrap().iter().map(|(path, _, _)| path.clone()).filter(|path| path.starts_with(start)).collect()
    }

    /// Fake Apple: web player page, script and catalog.
    async fn web() -> (AppleMusic, Log) {
        let log = Log::default();
        let token = jwt(3600);
        let serve = get(move |State(log): State<Log>, OriginalUri(uri): OriginalUri, headers: HeaderMap| {
            let token = token.clone();
            async move {
                let header =
                    |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                let path = uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_default();
                let refuse =
                    path.contains("songs/401") && log.lock().unwrap().iter().all(|(p, _, _)| !p.contains("songs/401"));
                log.lock().unwrap().push((path.clone(), header("authorization"), header("origin")));
                let file = match path.as_str() {
                    "/" => return (StatusCode::OK, r#"<html><script src="/other.js"></script><script type="module" crossorigin src="/assets/index~abc123.js"></script></html>"#.to_string()),
                    "/assets/index~abc123.js" => return (StatusCode::OK, format!(r#"const a="eyNotAToken",b={{t:"{token}"}};"#)),
                    _ if refuse => return (StatusCode::UNAUTHORIZED, String::new()),
                    p if p.starts_with("/v1/catalog/us/search?term=nothing") => return (StatusCode::OK, r#"{"results":{}}"#.to_string()),
                    p if p.starts_with("/v1/catalog/us/search?") => "search.json",
                    p if p.starts_with("/v1/catalog/us/songs/404") => return (StatusCode::NOT_FOUND, r#"{"errors":[{"status":"404"}]}"#.to_string()),
                    p if p.starts_with("/v1/catalog/us/songs/") || p.starts_with("/v1/catalog/de/songs/") => "song.json",
                    p if p.starts_with("/v1/catalog/us/albums/1559885420/tracks") => "album-tracks.json",
                    p if p.starts_with("/v1/catalog/us/albums/1559885420") => "album.json",
                    p if p.contains("/playlists/pl.x/tracks") && p.contains("offset=0") => "playlist-tracks.json",
                    p if p.contains("/playlists/pl.x/tracks") => "playlist-tracks-next.json",
                    p if p.starts_with("/v1/catalog/us/playlists/pl.x") => "playlist.json",
                    p if p.starts_with("/v1/catalog/us/artists/669771/view/top-songs") => "artist-top.json",
                    p if p.starts_with("/v1/catalog/us/artists/669771") => "artist.json",
                    _ => return (StatusCode::NOT_FOUND, String::new()),
                };
                (StatusCode::OK, fixture(file))
            }
        });
        let app = Router::new().fallback(serve).with_state(log.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());
        (AppleMusic::with_endpoints(format!("http://{at}"), format!("http://{at}/v1/catalog/")), log)
    }

    #[test]
    fn apple_music_identifiers_are_told_apart() {
        use Request::*;
        let us = || "us".to_string();
        assert_eq!(classify("amsearch: rick astley "), Some(Search("rick astley".into())));
        assert_eq!(classify("amsearch:"), None);
        assert_eq!(
            classify("https://music.apple.com/us/song/never-gonna-give-you-up/1559885421"),
            Some(Song(us(), "1559885421".into()))
        );
        assert_eq!(
            classify("https://music.apple.com/de/album/never-gonna-give-you-up/1559885420?i=1559885421"),
            Some(Song("de".into(), "1559885421".into()))
        );
        assert_eq!(
            classify("https://music.apple.com/us/album/whenever-you-need-somebody/1559885420"),
            Some(Album(us(), "1559885420".into()))
        );
        assert_eq!(classify("https://music.apple.com/album/1559885420"), Some(Album(us(), "1559885420".into())));
        assert_eq!(
            classify("https://music.apple.com/us/playlist/todays-hits/pl.f4d106fed2bd41149aaacabb233eb5eb"),
            Some(Playlist(us(), "pl.f4d106fed2bd41149aaacabb233eb5eb".into()))
        );
        assert_eq!(
            classify("https://www.music.apple.com/us/artist/rick-astley/669771"),
            Some(Artist(us(), "669771".into()))
        );
        for other in [
            "spsearch:x",
            "https://music.apple.com/us/station/x/ra.1",
            "https://music.apple.com/us/album/",
            "https://apple.com/us/album/x/1",
            "https://music.apple.com/us/album/x/bad id",
        ] {
            assert_eq!(classify(other), None, "{other}");
        }
    }

    #[test]
    fn the_token_is_found_in_the_web_players_script() {
        let token = jwt(3600);
        let script = format!(r#"x="eyJub3QiOiJhIHRva2VuIn0",y="ey.a.b",z={{developerToken:"{token}"}}"#);
        let (found, origin, left) = token_in(&script).unwrap();
        assert_eq!(found, token);
        assert_eq!(origin, "apple.com");
        assert!(left > Duration::from_secs(3000) && left <= Duration::from_secs(3600));
        assert!(token_in("no token here").is_none());
        assert!(token_in(&jwt(-5)).is_none(), "an expired token is no use");
        assert_eq!(
            script_in(r#"<script type="module" src="/assets/index~Zz9.js"></script>"#),
            Some("/assets/index~Zz9.js")
        );
        assert_eq!(script_in("<html></html>"), None);
    }

    #[tokio::test]
    async fn a_search_gives_the_songs_lavalink_gives() {
        let (apple, log) = web().await;
        let LoadResult::Search(tracks) = apple.load("amsearch:never gonna give you up").await.unwrap() else {
            panic!("not a search result")
        };
        assert_eq!(tracks.len(), 3);
        // same as Lavalink's, plus the artist link that LavaSrc leaves out
        let lavalink = track::decode(track::tests::APPLE).unwrap();
        assert_eq!(tracks[0].info, lavalink.info);
        let (extra, theirs) = (Extra::read(&tracks[0].details).unwrap(), Extra::read(&lavalink.details).unwrap());
        assert_eq!((extra.album_name, extra.album_url), (theirs.album_name, theirs.album_url));
        assert_eq!(extra.artist_url.as_deref(), Some("https://music.apple.com/us/artist/rick-astley/669771"));

        let (path, bearer, origin) = log.lock().unwrap().last().cloned().unwrap();
        assert_eq!(path, "/v1/catalog/us/search?term=never%20gonna%20give%20you%20up&limit=25&extend=artistUrl");
        assert!(bearer.starts_with("Bearer eyJhbGciOiJFUzI1NiJ9."));
        assert_eq!(origin, "https://apple.com");
    }

    #[tokio::test]
    async fn a_song_link_is_one_track_in_the_links_country() {
        let (apple, log) = web().await;
        let link = "https://music.apple.com/de/album/never-gonna-give-you-up/1559885420?i=1559885421";
        let LoadResult::Track(song) = apple.load(link).await.unwrap() else { panic!("not a track") };
        assert_eq!(song.info.identifier, "1559885421");
        assert_eq!(song.info.source_name, "applemusic");
        assert_eq!(song.info.isrc.as_deref(), Some("GBARL9300135"));
        assert_eq!(asked(&log, "/v1/"), ["/v1/catalog/de/songs/1559885421?extend=artistUrl"]);
    }

    #[tokio::test]
    async fn an_album_link_is_a_playlist_that_says_what_it_is() {
        let (apple, _) = web().await;
        let link = "https://music.apple.com/us/album/whenever-you-need-somebody/1559885420";
        let LoadResult::Playlist { name, selected, tracks, plugin_info } = apple.load(link).await.unwrap() else {
            panic!("not a playlist")
        };
        assert_eq!((name.as_str(), selected, tracks.len()), ("Whenever You Need Somebody", -1, 3));
        assert_eq!(plugin_info["type"], "album");
        assert_eq!(plugin_info["author"], "Rick Astley");
        assert_eq!(plugin_info["totalTracks"], 3);
        assert!(plugin_info["url"].as_str().unwrap().starts_with("https://music.apple.com/us/album/"));
        assert!(plugin_info["artworkUrl"].as_str().unwrap().ends_with("bb.jpg"));
        assert!(!plugin_info["artworkUrl"].as_str().unwrap().contains("{w}"));
    }

    #[tokio::test]
    async fn a_playlist_link_follows_its_pages() {
        let (apple, log) = web().await;
        let LoadResult::Playlist { name, tracks, plugin_info, .. } =
            apple.load("https://music.apple.com/us/playlist/todays-hits/pl.x").await.unwrap()
        else {
            panic!("not a playlist")
        };
        assert_eq!(name, "Today’s Hits");
        assert_eq!(tracks.len(), 5);
        assert_eq!(plugin_info["type"], "playlist");
        assert_eq!(plugin_info["author"], "Apple Music Hits");
        assert_eq!(
            asked(&log, "/v1/catalog/us/playlists/pl.x/tracks"),
            [
                "/v1/catalog/us/playlists/pl.x/tracks?limit=300&offset=0&extend=artistUrl",
                "/v1/catalog/us/playlists/pl.x/tracks?limit=300&offset=3&extend=artistUrl"
            ]
        );
    }

    #[tokio::test]
    async fn an_artist_link_is_the_artists_top_songs() {
        let (apple, _) = web().await;
        let LoadResult::Playlist { name, tracks, plugin_info, .. } =
            apple.load("https://music.apple.com/us/artist/rick-astley/669771").await.unwrap()
        else {
            panic!("not a playlist")
        };
        assert_eq!(name, "Rick Astley's Top Tracks");
        assert_eq!(tracks.len(), 3);
        assert_eq!(plugin_info["type"], "artist");
        assert_eq!(plugin_info["url"], "https://music.apple.com/us/artist/rick-astley/669771");
    }

    #[tokio::test]
    async fn the_token_is_fetched_once_and_again_when_apple_refuses_it() {
        let (apple, log) = web().await;
        apple.load("amsearch:a").await.unwrap();
        apple.load("amsearch:b").await.unwrap();
        assert_eq!(asked(&log, "/assets/").len(), 1);

        let result = apple.load("https://music.apple.com/us/song/x/401").await.unwrap();
        assert!(matches!(result, LoadResult::Track(_)), "{result:?}");
        assert_eq!(asked(&log, "/assets/").len(), 2);
        assert_eq!(asked(&log, "/v1/catalog/us/songs/401").len(), 2);
    }

    #[tokio::test]
    async fn nothing_found_is_empty_and_an_unreachable_apple_is_an_error() {
        let (apple, _) = web().await;
        assert_eq!(apple.load("amsearch:nothing").await, Some(LoadResult::Empty));
        assert_eq!(apple.load("https://music.apple.com/us/song/x/404").await, Some(LoadResult::Empty));
        assert_eq!(apple.load("ytsearch:x").await, None);
        assert!(apple.mirrored(&crate::source::tests::info("applemusic")));
        assert_eq!(apple.name(), "applemusic");

        let dead = AppleMusic::with_endpoints("http://127.0.0.1:1".into(), "http://127.0.0.1:1/v1/catalog/".into());
        let Some(LoadResult::Error(failure)) = dead.load("amsearch:x").await else { panic!("not an error") };
        assert_eq!(failure.severity, Severity::Suspicious);
        assert_eq!(failure.message, "Apple Music did not answer");
    }
}
