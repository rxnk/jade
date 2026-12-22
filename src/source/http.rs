//! Plain links to audio files and streams, like lavaplayer's `http` source.
//!
//! Off unless `JADE_HTTP` is set, since users can make us fetch any URL. Only public addresses are
//! allowed.

use std::time::{Duration, Instant};

use super::{BoxFuture, Failure, LoadResult, Source, Stream};
use crate::{
    audio::deck::{Probed, probe},
    track::{Track, TrackInfo},
};

pub struct Http {
    public_only: bool,
}

impl Http {
    /// Tests turn `public_only` off to reach their local server.
    pub fn new(public_only: bool) -> Http {
        Http { public_only }
    }

    fn at(&self, url: &str) -> Stream {
        let expires_at = Instant::now() + Duration::from_secs(86_400);
        Stream { url: url.to_string(), headers: Vec::new(), length: None, expires_at, public_only: self.public_only }
    }
}

fn track(url: &str, probed: Probed) -> Track {
    let info = TrackInfo {
        identifier: url.to_string(),
        is_seekable: probed.length_ms.is_some(),
        author: probed.artist.unwrap_or_else(|| "Unknown artist".to_string()),
        length: probed.length_ms.unwrap_or(i64::MAX as u64),
        is_stream: probed.length_ms.is_none(),
        position: 0,
        title: probed.title.unwrap_or_else(|| "Unknown title".to_string()),
        uri: Some(url.to_string()),
        artwork_url: None,
        isrc: None,
        source_name: "http".to_string(),
    };
    let mut details = (probed.container.len() as u16).to_be_bytes().to_vec();
    details.extend(probed.container.bytes());
    Track { info, details }
}

impl Source for Http {
    fn name(&self) -> &'static str {
        "http"
    }

    fn load<'a>(&'a self, identifier: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
        Box::pin(async move {
            if !identifier.starts_with("http://") && !identifier.starts_with("https://") {
                return None;
            }
            let started = Instant::now();
            let result = match probe(self.at(identifier)).await {
                Ok(probed) => {
                    let ms = started.elapsed().as_millis() as u64;
                    tracing::debug!(kind = probed.container, length_ms = probed.length_ms, ms, "link opened");
                    LoadResult::Track(track(identifier, probed))
                }
                // lavaplayer treats a 404 as no result
                Err(failure) if failure.cause.starts_with("HTTP 404") => LoadResult::Empty,
                Err(failure) => LoadResult::Error(failure),
            };
            Some(result)
        })
    }

    fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Result<Stream, Failure>> {
        Box::pin(async move { Ok(self.at(&info.identifier)) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audio::deck::{Deck, DeckRead, tests::serve},
        source::Severity,
        track,
    };

    async fn loaded(http: &Http, url: &str) -> Track {
        match http.load(url).await {
            Some(LoadResult::Track(track)) => track,
            other => panic!("{url}: {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_to_an_audio_file_is_one_track_as_lavalink_has_it() {
        let (base, _) = serve().await;
        let http = Http::new(false);
        let url = format!("{base}/full/tone.flac");
        let track = loaded(&http, &url).await;
        assert_eq!(
            (track.info.source_name.as_str(), &track.info.identifier, &track.info.uri),
            ("http", &url, &Some(url.clone()))
        );
        assert_eq!((track.info.title.as_str(), track.info.author.as_str()), ("Unknown title", "Unknown artist"));
        assert!((1950..=2100).contains(&track.info.length), "{} ms", track.info.length);
        assert!(track.info.is_seekable && !track.info.is_stream);
        assert_eq!((&track.info.artwork_url, &track.info.isrc), (&None, &None));
        assert_eq!(track.details, b"\x00\x04flac");
        assert_eq!(track::decode(&track::encode(&track)).unwrap(), track);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_does_not_say_how_long_it_is_loads_as_a_stream() {
        let (base, _) = serve().await;
        // fragmented MP4 keeps its length somewhere we don't look
        let track = loaded(&Http::new(false), &format!("{base}/full/tone.m4a")).await;
        assert_eq!(track.details, b"\x00\x03mp4");
        assert_eq!((track.info.length, track.info.is_stream, track.info.is_seekable), (i64::MAX as u64, true, false));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_kind_of_file_is_named_and_its_tags_are_the_title_and_author() {
        let (base, _) = serve().await;
        let http = Http::new(false);
        let kinds = [
            ("tone.webm", "matroska/webm"),
            ("tone-tagged.mp3", "mp3"),
            ("tone-plain.m4a", "mp4"),
            ("tone.ogg", "ogg"),
            ("tone.flac", "flac"),
            ("tone.wav", "wav"),
        ];
        for (name, container) in kinds {
            let track = loaded(&http, &format!("{base}/full/{name}")).await;
            let mut details = (container.len() as u16).to_be_bytes().to_vec();
            details.extend(container.bytes());
            assert_eq!(track.details, details, "{name}");
            assert!((1900..=2150).contains(&track.info.length), "{name}: {} ms", track.info.length);
            if ["tone-tagged.mp3", "tone.ogg", "tone-plain.m4a"].contains(&name) {
                assert_eq!((track.info.title.as_str(), track.info.author.as_str()), ("A Tone", "jade"), "{name}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_kind_of_file_plays() {
        let (base, _) = serve().await;
        let http = Http::new(false);
        for name in ["tone-tagged.mp3", "tone.ogg", "tone.flac", "tone.wav", "tone-plain.m4a"] {
            let track = loaded(&http, &format!("{base}/full/{name}")).await;
            let stream = http.stream(&track.info).await.unwrap();
            assert_eq!((&stream.url, stream.length), (&track.info.identifier, None));
            let (mut deck, mut frames, started) = (Deck::open(stream, 500), 0, std::time::Instant::now());
            loop {
                match deck.read() {
                    DeckRead::Frame(_) => frames += 1,
                    DeckRead::Finished => break,
                    DeckRead::Failed(failure) => panic!("{name}: {failure:?}"),
                    DeckRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
                }
                assert!(started.elapsed() < Duration::from_secs(10), "{name}: stalled");
            }
            assert!((95..=108).contains(&frames), "{name}: {frames} frames");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_not_a_link_is_left_alone_and_what_is_not_audio_says_so() {
        let (base, _) = serve().await;
        let http = Http::new(false);
        assert_eq!(http.load("ytsearch:a song").await, None);
        assert_eq!(http.load("ftp://files.example/a.mp3").await, None);
        assert_eq!(http.load(&format!("{base}/full/missing.mp3")).await, Some(LoadResult::Empty));
        let Some(LoadResult::Error(failure)) = http.load(&format!("{base}/full/not-audio.txt")).await else {
            panic!("text loaded")
        };
        assert_eq!((failure.message.as_str(), failure.severity), ("Unknown file format.", Severity::Common));
        let Some(LoadResult::Error(failure)) = http.load("http://127.0.0.1:1/a.mp3").await else { panic!("loaded") };
        assert_eq!(
            (failure.message.as_str(), failure.severity),
            ("Connecting to the URL failed.", Severity::Suspicious)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_addresses_on_the_public_internet_are_fetched() {
        let (base, seen) = serve().await;
        let http = Http::new(true);
        let port = base.rsplit(':').next().unwrap();
        let private = [
            format!("{base}/full/tone.m4a"),
            format!("http://localhost:{port}/full/tone.m4a"),
            format!("http://[::1]:{port}/full/tone.m4a"),
            format!("http://2130706433:{port}/full/tone.m4a"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "http://10.0.0.1/a.mp3".to_string(),
        ];
        for url in &private {
            let Some(LoadResult::Error(failure)) = http.load(url).await else { panic!("{url} was fetched") };
            assert_eq!(failure.severity, Severity::Common, "{url}: {failure:?}");
            // not through a stored or made-up track either
            let info = TrackInfo { identifier: url.clone(), ..crate::source::tests::info("http") };
            let stream = http.stream(&info).await;
            assert!(stream.is_err() || stream.is_ok_and(|stream| stream.public_only), "{url}");
        }
        assert!(seen.lock().unwrap().is_empty(), "{:?}", seen.lock().unwrap());

        let guarded = Stream {
            public_only: true,
            ..crate::source::tests::stream(&format!("http://localhost:{port}/full/tone.m4a"))
        };
        let mut deck = Deck::open(guarded, 500);
        let failure = loop {
            match deck.read() {
                DeckRead::Failed(failure) => break failure,
                DeckRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
                _ => panic!("a private address was played"),
            }
        };
        assert_eq!(failure.message, "The stream could not be opened");
        assert!(seen.lock().unwrap().is_empty());
    }
}
