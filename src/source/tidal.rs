//! Tidal track metadata, read from the public page. Audio comes from the matching YouTube video.
//!
//! Tracks only. Album pages don't list their tracks, and the API needs an account.

use std::time::Duration;

use serde_json::Value;

use crate::{
    source::{BoxFuture, Failure, LoadResult, Severity, Source, Stream},
    track::{Extra, Track, TrackInfo},
};

const SITE: &str = "https://tidal.com/";

pub struct Tidal {
    http: reqwest::Client,
    site: String,
}

fn track_id(identifier: &str) -> Option<String> {
    let url = reqwest::Url::parse(identifier).ok().filter(|url| matches!(url.scheme(), "http" | "https"))?;
    if !matches!(url.host_str()?, "tidal.com" | "www.tidal.com" | "listen.tidal.com") {
        return None;
    }
    // also /browse/track/1, /album/2/track/1, and a trailing /u on share links
    let mut segments = url.path().split('/').skip_while(|part| *part != "track").skip(1);
    segments.next().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).map(str::to_string)
}

/// Parses `PT1H3M34S`.
fn length_ms(text: &str) -> Option<u64> {
    let (mut seconds, mut number) = (0, String::new());
    for c in text.strip_prefix("PT")?.chars() {
        if c.is_ascii_digit() {
            number.push(c);
            continue;
        }
        let unit = match c {
            'H' => 3600,
            'M' => 60,
            'S' => 1,
            _ => return None,
        };
        seconds += std::mem::take(&mut number).parse::<u64>().ok()? * unit;
    }
    Some(seconds * 1000)
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_string)
}

fn track_in(page: &str, id: &str) -> Option<Track> {
    let scripts = page.split("<script type=\"application/ld+json\">").skip(1);
    let described = scripts.filter_map(|rest| serde_json::from_str::<Value>(rest.split("</script>").next()?).ok());
    let song = described.into_iter().find(|value| value["@type"] == "MusicRecording")?;
    let artists: Vec<&str> =
        song["byArtist"].as_array().into_iter().flatten().filter_map(|artist| artist["name"].as_str()).collect();
    let extra = Extra {
        album_name: text(&song["inAlbum"]["name"]),
        album_url: text(&song["inAlbum"]["url"]),
        artist_url: text(&song["byArtist"][0]["url"]),
        ..Extra::default()
    };
    Some(Track {
        info: TrackInfo {
            identifier: id.to_string(),
            is_seekable: true,
            author: if artists.is_empty() { "Unknown Artist".to_string() } else { artists.join(", ") },
            length: song["duration"].as_str().and_then(length_ms).unwrap_or(0),
            is_stream: false,
            position: 0,
            title: text(&song["name"])?,
            uri: Some(format!("{SITE}track/{id}")),
            artwork_url: text(&song["image"]),
            isrc: text(&song["isrcCode"]),
            source_name: "tidal".to_string(),
        },
        details: extra.details(),
    })
}

impl Tidal {
    pub fn new() -> Tidal {
        Tidal::with_site(SITE.to_string())
    }

    /// Needs a trailing slash.
    fn with_site(site: String) -> Tidal {
        let http = reqwest::Client::builder()
            .user_agent(concat!("jade/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default();
        Tidal { http, site }
    }

    async fn find(&self, id: &str) -> Result<LoadResult, String> {
        let response = self.http.get(format!("{}track/{id}", self.site)).send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(LoadResult::Empty);
        }
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        let page = response.text().await.map_err(|e| e.to_string())?;
        track_in(&page, id).map(LoadResult::Track).ok_or_else(|| "the page describes no track".to_string())
    }
}

impl Source for Tidal {
    fn name(&self) -> &'static str {
        "tidal"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            let id = track_id(identifier)?;
            Some(self.find(&id).await.unwrap_or_else(|cause| {
                tracing::warn!(identifier, cause, "tidal did not answer");
                LoadResult::Error(Failure::new(Severity::Suspicious, "Tidal did not answer", cause))
            }))
        })
    }

    fn stream<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(async { Err(Failure::new(Severity::Fault, "A Tidal track has no stream of its own", "")) })
    }

    fn mirrored(&self, _: &TrackInfo) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><script type="application/ld+json">{"@type":"Organization"}</script>
        <script type="application/ld+json">{"@type":"MusicRecording","byArtist":[{"name":"A","url":"https://tidal.com/artist/1"},
        {"name":"B"}],"duration":"PT3M34S","image":"https://img.example/1.jpg","inAlbum":{"name":"Album"},
        "isrcCode":"PLL431541907","name":"Internal Calm"}</script></html>"#;

    #[test]
    fn only_links_to_a_track_are_tidals() {
        for link in [
            "https://tidal.com/track/12",
            "https://listen.tidal.com/album/3/track/12",
            "https://tidal.com/browse/track/12/u",
        ] {
            assert_eq!(track_id(link).as_deref(), Some("12"), "{link}");
        }
        for other in
            ["https://tidal.com/album/3", "https://tidal.com/track/x", "https://tidal.com.evil.example/track/1", "x"]
        {
            assert_eq!(track_id(other), None, "{other}");
        }
    }

    #[test]
    fn a_length_is_read_as_the_page_writes_it() {
        assert_eq!(length_ms("PT3M34S"), Some(214_000));
        assert_eq!(length_ms("PT1H2S"), Some(3_602_000));
        assert_eq!((length_ms("3:34"), length_ms("PTxS")), (None, None));
    }

    #[test]
    fn a_page_describes_its_track() {
        let info = track_in(PAGE, "12").unwrap().info;
        assert_eq!((info.title.as_str(), info.author.as_str(), info.length), ("Internal Calm", "A, B", 214_000));
        assert_eq!(info.isrc.as_deref(), Some("PLL431541907"));
        assert_eq!(track_in("<html></html>", "12"), None);
    }

    #[tokio::test]
    async fn an_unreachable_tidal_is_an_error() {
        let gone = Tidal::with_site("http://127.0.0.1:1/".into());
        assert!(matches!(gone.load("https://tidal.com/track/1").await, Some(LoadResult::Error(_))));
        assert_eq!(gone.load("https://example.com/track/1").await, None);
    }
}
