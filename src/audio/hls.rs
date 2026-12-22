//! HLS, read as one long file: SoundCloud's fMP4 playlists and YouTube's live streams (plain AAC
//! segments).

use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    time::{Duration, Instant},
};

use reqwest::{Url, header::HeaderMap};
use symphonia::core::io::MediaSource;
use tokio::sync::mpsc;

use crate::source::media_client;

pub const ATTEMPTS: usize = 3;
const RETRY_AFTER: Duration = Duration::from_millis(250);
/// SoundCloud's are 10 s of audio, about 200 KB.
const PART_TIMEOUT: Duration = Duration::from_secs(20);
/// Segments fetched ahead, about half a minute.
const AHEAD: usize = 2;
/// How far behind the newest segment we join a live stream.
const BEHIND_LIVE: usize = 3;
/// A live stream with nothing new for this long is over.
const LIVE_OVER_AFTER: Duration = Duration::from_secs(60);

pub fn is_playlist(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| url.path().to_ascii_lowercase().ends_with(".m3u8"))
}

/// The init segment, if any, and every segment with its start time in ms.
#[derive(Debug)]
pub struct Playlist {
    pub header: Option<Url>,
    pub segments: Vec<(Url, u64)>,
    pub live: bool,
    /// Media sequence number of the first segment, and the target duration.
    pub first: u64,
    pub target: Duration,
}

pub fn parse(text: &str, base: &Url) -> Result<Playlist, &'static str> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err("not a playlist");
    }
    let (mut header, mut segments, mut ended) = (None, Vec::new(), false);
    let (mut first, mut target) = (0, 5);
    // in seconds
    let (mut at, mut length) = (0.0, 0.0);
    for line in lines {
        if line.starts_with("#EXT-X-STREAM-INF") {
            // we'd have to pick a quality, and no source gives us one of these yet
            return Err("a playlist of playlists");
        } else if line.starts_with("#EXT-X-KEY") && !line.contains("METHOD=NONE") {
            return Err("the stream is encrypted");
        } else if line.starts_with("#EXT-X-BYTERANGE") || line.starts_with("#EXT-X-MAP") && line.contains("BYTERANGE=")
        {
            return Err("segments cut out of one file");
        } else if let Some(attributes) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = attributes.split_once("URI=\"").and_then(|(_, rest)| rest.split_once('"')).map(|(uri, _)| uri);
            header =
                Some(base.join(uri.ok_or("a header with no address")?).map_err(|_| "a header with a bad address")?);
        } else if let Some(number) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            first = number.trim().parse().map_err(|_| "a playlist with a bad number")?;
        } else if let Some(seconds) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target = seconds.trim().parse::<u64>().unwrap_or(target).clamp(1, 30);
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if let Some(seconds) = line.strip_prefix("#EXTINF:") {
            length = seconds.split(',').next().and_then(|seconds| seconds.trim().parse().ok()).unwrap_or(0.0);
        } else if !line.starts_with('#') {
            let url = base.join(line).map_err(|_| "a segment with a bad address")?;
            segments.push((url, (at * 1000.0) as u64));
            at += std::mem::take(&mut length);
        }
    }
    if segments.is_empty() {
        return Err("the playlist has no segments");
    }
    Ok(Playlist { header, segments, live: !ended, first, target: Duration::from_secs(target) })
}

async fn fetch(url: &Url, headers: &HeaderMap) -> Result<Vec<u8>, String> {
    let request = media_client().get(url.clone()).headers(headers.clone());
    let whole = async {
        let response = request.send().await.map_err(|e| e.to_string())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("HTTP {status}"));
        }
        response.bytes().await.map(|bytes| bytes.to_vec()).map_err(|e| e.to_string())
    };
    tokio::time::timeout(PART_TIMEOUT, whole).await.map_err(|_| "timed out".to_string())?
}

/// `fetch` with retries.
async fn fetch_sturdy(url: &Url, headers: &HeaderMap) -> Result<Vec<u8>, String> {
    let mut fetched = fetch(url, headers).await;
    for _ in 1..ATTEMPTS {
        if fetched.is_ok() {
            break;
        }
        tokio::time::sleep(RETRY_AFTER).await;
        fetched = fetch(url, headers).await;
    }
    fetched
}

/// AAC segments start with an ID3 timestamp, which only gets in the way mid-stream.
fn without_tag(mut part: Vec<u8>) -> Vec<u8> {
    if let [b'I', b'D', b'3', _, _, _, a, b, c, d, ..] = part[..] {
        let size = [a, b, c, d].iter().fold(0, |size, byte| size << 7 | usize::from(byte & 0x7F));
        part.drain(..(size + 10).min(part.len()));
    }
    part
}

/// Keep reloading a live playlist and send its segments until it ends or nobody is listening.
async fn follow(url: Url, headers: HeaderMap, mut playlist: Playlist, sender: mpsc::Sender<io::Result<Vec<u8>>>) {
    if let Some(header) = &playlist.header {
        let header = fetch_sturdy(header, &headers).await.map_err(io::Error::other);
        let failed = header.is_err();
        if sender.send(header).await.is_err() || failed {
            return;
        }
    }
    let mut next = playlist.first + playlist.segments.len().saturating_sub(BEHIND_LIVE) as u64;
    let mut newest = Instant::now();
    let mut missed = 0;
    loop {
        // we fell behind and those segments are gone
        next = next.max(playlist.first);
        for (part, _) in playlist.segments.iter().skip((next - playlist.first) as usize) {
            next += 1;
            newest = Instant::now();
            let part = match fetch_sturdy(part, &headers).await {
                Ok(part) => Ok(without_tag(part)),
                // losing one is just a skip, losing several means it's over
                Err(_) if missed + 1 < ATTEMPTS => {
                    missed += 1;
                    continue;
                }
                Err(cause) => Err(io::Error::other(format!("a part of the live stream: {cause}"))),
            };
            missed = 0;
            let failed = part.is_err();
            if sender.send(part).await.is_err() || failed {
                return;
            }
        }
        if !playlist.live || newest.elapsed() > LIVE_OVER_AFTER {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(playlist.target / 2) => {}
            _ = sender.closed() => return,
        }
        let text = fetch_sturdy(&url, &headers).await;
        match text.and_then(|text| parse(&String::from_utf8_lossy(&text), &url).map_err(str::to_string)) {
            Ok(grown) => playlist = grown,
            Err(cause) => {
                let _ = sender.send(Err(io::Error::other(format!("the live playlist: {cause}")))).await;
                return;
            }
        }
    }
}

/// Start fetching from the segment containing `start_ms`. Also returns where that segment begins.
pub async fn open(url: &str, headers: HeaderMap, start_ms: u64) -> Result<(Box<dyn MediaSource>, u64), String> {
    let url = Url::parse(url).map_err(|e| e.to_string())?;
    let text = fetch(&url, &headers).await.map_err(|cause| format!("the playlist: {cause}"))?;
    let playlist = parse(&String::from_utf8_lossy(&text), &url)?;
    if playlist.live {
        let (sender, fetched) = mpsc::channel(AHEAD);
        tokio::spawn(follow(url, headers, playlist, sender));
        return Ok((Box::new(Parts { fetched, part: Cursor::default() }), 0));
    }
    let first = playlist.segments.iter().rposition(|(_, at)| *at <= start_ms).unwrap_or(0);
    let from_ms = playlist.segments[first].1;
    let segments = playlist.segments.into_iter().skip(first).map(|(url, _)| url);
    let parts: Vec<Url> = playlist.header.into_iter().chain(segments).collect();
    let (sender, parts_read) = mpsc::channel(AHEAD);
    tokio::spawn(async move {
        for (number, part) in parts.iter().enumerate() {
            let mut fetched = Err(String::new());
            for attempt in 0..ATTEMPTS {
                if attempt > 0 {
                    tokio::time::sleep(RETRY_AFTER).await;
                }
                fetched = fetch(part, &headers).await;
                if fetched.is_ok() || sender.is_closed() {
                    break;
                }
            }
            let failed = fetched.is_err();
            let part = fetched.map_err(|cause| io::Error::other(format!("part {number} of {}: {cause}", parts.len())));
            // the deck is gone
            if sender.send(part).await.is_err() || failed {
                return;
            }
        }
    });
    Ok((Box::new(Parts { fetched: parts_read, part: Cursor::default() }), from_ms))
}

/// The segments back to back. Reading blocks, so only use it from the decoder thread.
struct Parts {
    fetched: mpsc::Receiver<io::Result<Vec<u8>>>,
    part: Cursor<Vec<u8>>,
}

impl Read for Parts {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = self.part.read(buffer)?;
            if read > 0 || buffer.is_empty() {
                return Ok(read);
            }
            match self.fetched.blocking_recv() {
                Some(part) => self.part = Cursor::new(part?),
                None => return Ok(0),
            }
        }
    }
}

impl Seek for Parts {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "an HLS stream is read from start to end"))
    }
}

impl MediaSource for Parts {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://media.example/a/b/playlist.m3u8?sig=1").unwrap()
    }

    #[test]
    fn a_playlist_is_known_by_its_path() {
        assert!(is_playlist("https://media.example/a/playlist.m3u8?Policy=x"));
        assert!(is_playlist("https://media.example/a/PLAYLIST.M3U8"));
        assert!(!is_playlist("https://media.example/a/audio.mp4?file=playlist.m3u8"));
        assert!(!is_playlist("not a url"));
    }

    #[test]
    fn the_header_and_the_fragments_are_listed_in_order() {
        let text = "#EXTM3U\n#EXT-X-VERSION:7\r\n#EXT-X-MAP:URI=\"init.mp4?sig=2\"\n#EXTINF:10.0,\ndata000.m4s?sig=3\n\n#EXTINF:9.9,\nhttps://other.example/data001.m4s\n#EXT-X-ENDLIST\n";
        let playlist = parse(text, &base()).unwrap();
        assert_eq!(playlist.header.unwrap().as_str(), "https://media.example/a/b/init.mp4?sig=2");
        let segments: Vec<(&str, u64)> = playlist.segments.iter().map(|(url, at)| (url.as_str(), *at)).collect();
        assert_eq!(
            segments,
            [("https://media.example/a/b/data000.m4s?sig=3", 0), ("https://other.example/data001.m4s", 10_000)]
        );
        // recorded from SoundCloud
        let real = std::fs::read_to_string("tests/fixtures/soundcloud/playlist.m3u8").unwrap();
        let playlist = parse(&real, &base()).unwrap();
        assert!(playlist.header.unwrap().path().ends_with("/init.mp4"));
        assert!(playlist.segments[0].0.path().ends_with("/data000.m4s"));
        assert_eq!(playlist.segments.len(), real.lines().filter(|line| line.starts_with("#EXTINF")).count());
    }

    #[test]
    fn each_fragment_knows_where_in_the_track_it_starts() {
        let text = std::fs::read_to_string("tests/fixtures/audio/hls.m3u8").unwrap();
        let starts: Vec<u64> = parse(&text, &base()).unwrap().segments.iter().map(|(_, at)| *at).collect();
        assert_eq!(starts, [0, 510, 1021, 1509, 2020]);
    }

    #[test]
    fn a_playlist_with_no_end_is_live() {
        let live = "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:2153644\n#EXTINF:5.0,\na.ts\n";
        let playlist = parse(live, &base()).unwrap();
        assert!(playlist.live);
        assert_eq!((playlist.first, playlist.target), (2_153_644, Duration::from_secs(5)));
        assert!(!parse(&format!("{live}#EXT-X-ENDLIST\n"), &base()).unwrap().live);
    }

    #[test]
    fn the_tag_in_front_of_a_piece_of_aac_is_cut_off() {
        let tagged = [b"ID3\x04\x00\x00\x00\x00\x00\x03abc".as_slice(), &[0xFF, 0xF1, 7]].concat();
        assert_eq!(without_tag(tagged), [0xFF, 0xF1, 7]);
        assert_eq!(without_tag(vec![0xFF, 0xF1, 7]), [0xFF, 0xF1, 7]);
        assert!(without_tag(b"ID3\x04\x00\x00\x7F\x7F\x7F\x7Fshort".to_vec()).is_empty());
    }

    /// Gains one segment per reload and ends with the sixth.
    #[tokio::test]
    async fn a_live_stream_is_joined_near_its_end_and_followed_until_it_is_over() {
        use axum::{Router, extract::Path, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        static READ: AtomicUsize = AtomicUsize::new(3);
        let list = || async {
            let last = (READ.fetch_add(1, SeqCst) + 1).min(6);
            // sliding window of four
            let first = last.saturating_sub(4);
            let parts: String = (first..last).map(|n| format!("#EXTINF:1,\n/part/{n}\n")).collect();
            let end = if last == 6 { "#EXT-X-ENDLIST\n" } else { "" };
            format!("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n{parts}{end}")
        };
        let app = Router::new()
            .route("/live.m3u8", get(list))
            .route("/part/{n}", get(|Path(n): Path<String>| async move { format!("<{n}>") }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/live.m3u8", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut parts, from) = open(&url, HeaderMap::new(), 0).await.unwrap();
        assert_eq!(from, 0);
        let read = tokio::task::spawn_blocking(move || {
            let mut all = String::new();
            parts.read_to_string(&mut all).unwrap();
            all
        });
        assert_eq!(read.await.unwrap(), "<1><2><3><4><5>");
    }

    #[test]
    fn a_playlist_jade_cannot_play_is_refused_with_the_reason() {
        let refused = |text: &str| parse(text, &base()).unwrap_err();
        assert_eq!(refused("<html>not found</html>"), "not a playlist");
        assert_eq!(refused("#EXTM3U\n#EXT-X-ENDLIST\n"), "the playlist has no segments");
        assert_eq!(refused("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\nlow.m3u8\n"), "a playlist of playlists");
        assert_eq!(
            refused("#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n#EXTINF:1,\na.m4s\n#EXT-X-ENDLIST\n"),
            "the stream is encrypted"
        );
        assert_eq!(
            refused("#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:10@0\na.mp4\n#EXT-X-ENDLIST\n"),
            "segments cut out of one file"
        );
        assert!(parse("#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\na.m4s\n#EXT-X-ENDLIST\n", &base()).is_ok());
    }
}
