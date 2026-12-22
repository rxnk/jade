//! lavaplayer's binary track format, the `encoded` string of Lavalink's API.
//!
//! ```text
//! u32 BE   (flags << 30) | body length     flags bit 0: a version byte follows
//! u8       version (1 when the flag is clear)
//! utf      title          utf = u16 BE byte length + Java modified UTF-8
//! utf      author
//! i64 BE   length in ms
//! utf      identifier
//! u8       is_stream
//! [v>=2]   u8 present + utf   uri
//! [v>=3]   u8 present + utf   artwork url
//! [v>=3]   u8 present + utf   isrc
//! utf      source name
//! bytes    details the source appends, up to the last 8 bytes
//! i64 BE   position in ms
//! ```

use std::fmt;

use base64::{Engine, engine::general_purpose::STANDARD};

const VERSIONED: u32 = 1;
const VERSION: u8 = 3;

#[derive(Debug, Clone, PartialEq)]
pub struct TrackInfo {
    pub identifier: String,
    pub is_seekable: bool,
    pub author: String,
    pub length: u64,
    pub is_stream: bool,
    pub position: u64,
    pub title: String,
    pub uri: Option<String>,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
    pub source_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub info: TrackInfo,
    /// Whatever the source wrote after its name, untouched.
    pub details: Vec<u8>,
}

/// What LavaSrc appends for Spotify and Apple Music.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Extra {
    pub album_name: Option<String>,
    pub album_url: Option<String>,
    pub artist_url: Option<String>,
    pub artist_artwork_url: Option<String>,
    pub preview_url: Option<String>,
    pub is_preview: bool,
}

impl Extra {
    pub fn details(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for text in [&self.album_name, &self.album_url, &self.artist_url, &self.artist_artwork_url, &self.preview_url] {
            write_nullable_utf(&mut out, text);
        }
        out.push(self.is_preview as u8);
        out
    }

    /// `None` unless it's exactly these six fields.
    pub fn read(details: &[u8]) -> Option<Extra> {
        let mut r = Reader(details);
        let extra = Extra {
            album_name: r.nullable_utf().ok()?,
            album_url: r.nullable_utf().ok()?,
            artist_url: r.nullable_utf().ok()?,
            artist_artwork_url: r.nullable_utf().ok()?,
            preview_url: r.nullable_utf().ok()?,
            is_preview: r.u8().ok()? != 0,
        };
        r.0.is_empty().then_some(extra)
    }
}

#[derive(Debug, PartialEq)]
pub struct TrackError(&'static str);

impl fmt::Display for TrackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid track: {}", self.0)
    }
}

pub fn decode(encoded: &str) -> Result<Track, TrackError> {
    let bytes = STANDARD.decode(encoded.trim()).map_err(|_| TrackError("not base64"))?;
    let mut r = Reader(&bytes);
    let header = u32::from_be_bytes(r.take(4)?.try_into().map_err(|_| TrackError("short header"))?);
    let body = r.take((header & 0x3FFF_FFFF) as usize)?;
    let mut r = Reader(body);

    let version = if (header >> 30) & VERSIONED != 0 { r.u8()? } else { 1 };
    if !(1..=VERSION).contains(&version) {
        return Err(TrackError("unknown version"));
    }
    let title = r.utf()?;
    let author = r.utf()?;
    let length = r.millis()?;
    let identifier = r.utf()?;
    let is_stream = r.u8()? != 0;
    let uri = if version >= 2 { r.nullable_utf()? } else { None };
    let artwork_url = if version >= 3 { r.nullable_utf()? } else { None };
    let isrc = if version >= 3 { r.nullable_utf()? } else { None };
    let source_name = r.utf()?;
    let rest = r.0;
    let details_len = rest.len().checked_sub(8).ok_or(TrackError("no position"))?;
    let (details, position) = rest.split_at(details_len);
    let position = Reader(position).millis()?;

    Ok(Track {
        info: TrackInfo {
            identifier,
            is_seekable: !is_stream,
            author,
            length,
            is_stream,
            position,
            title,
            uri,
            artwork_url,
            isrc,
            source_name,
        },
        details: details.to_vec(),
    })
}

pub fn encode(track: &Track) -> String {
    let info = &track.info;
    let mut body = vec![VERSION];
    write_utf(&mut body, &info.title);
    write_utf(&mut body, &info.author);
    body.extend((info.length.min(i64::MAX as u64) as i64).to_be_bytes());
    write_utf(&mut body, &info.identifier);
    body.push(info.is_stream as u8);
    for text in [&info.uri, &info.artwork_url, &info.isrc] {
        write_nullable_utf(&mut body, text);
    }
    write_utf(&mut body, &info.source_name);
    body.extend(&track.details);
    body.extend((info.position.min(i64::MAX as u64) as i64).to_be_bytes());

    let mut out = ((body.len() as u32) | VERSIONED << 30).to_be_bytes().to_vec();
    out.extend(body);
    STANDARD.encode(out)
}

/// Java's `writeUTF` stops at 65535 bytes, so cut longer strings at a character.
fn write_utf(out: &mut Vec<u8>, text: &str) {
    let mut text = text;
    let mut bytes = cesu8::to_java_cesu8(text);
    while bytes.len() > u16::MAX as usize {
        let cut = (0..text.len() / 2 + 1).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
        text = &text[..cut];
        bytes = cesu8::to_java_cesu8(text);
    }
    out.extend((bytes.len() as u16).to_be_bytes());
    out.extend(bytes.iter());
}

fn write_nullable_utf(out: &mut Vec<u8>, text: &Option<String>) {
    out.push(text.is_some() as u8);
    if let Some(text) = text {
        write_utf(out, text);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], TrackError> {
        if n > self.0.len() {
            return Err(TrackError("ends early"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, TrackError> {
        Ok(self.take(1)?[0])
    }

    /// Negative values shouldn't happen, treat them as 0.
    fn millis(&mut self) -> Result<u64, TrackError> {
        let bytes: [u8; 8] = self.take(8)?.try_into().map_err(|_| TrackError("ends early"))?;
        Ok(u64::try_from(i64::from_be_bytes(bytes)).unwrap_or(0))
    }

    fn utf(&mut self) -> Result<String, TrackError> {
        let len = u16::from_be_bytes([self.u8()?, self.u8()?]) as usize;
        cesu8::from_java_cesu8(self.take(len)?).map(|text| text.into_owned()).map_err(|_| TrackError("bad text"))
    }

    fn nullable_utf(&mut self) -> Result<Option<String>, TrackError> {
        if self.u8()? != 0 { self.utf().map(Some) } else { Ok(None) }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    /// From Lavalink 4.2.2 with LavaSrc 4.8.3, first result of an `spsearch:`.
    pub const SPOTIFY: &str = "QAABdAMAF05ldmVyIEdvbm5hIEdpdmUgWW91IFVwAAtSaWNrIEFzdGxleQAAAAAAA0JFABY0UFRHM1o2ZWhHa0JGd2p5YnpXa1I4AAEANWh0dHBzOi8vb3Blbi5zcG90aWZ5LmNvbS90cmFjay80UFRHM1o2ZWhHa0JGd2p5YnpXa1I4AQBAaHR0cHM6Ly9pLnNjZG4uY28vaW1hZ2UvYWI2NzYxNmQwMDAwYjI3MzE1ZWJiZWRhYWNlZjYxYWYyNDQyNjJhOAEADEdCQVJMOTMwMDEzNQAHc3BvdGlmeQEAGldoZW5ldmVyIFlvdSBOZWVkIFNvbWVib2R5AQA1aHR0cHM6Ly9vcGVuLnNwb3RpZnkuY29tL2FsYnVtLzZlVVcwd3hXdHprRmRhRUZzVEp0bzYBADZodHRwczovL29wZW4uc3BvdGlmeS5jb20vYXJ0aXN0LzBneHlIU3RVc3FwTWFkUlYwRGkxUXQAAAAAAAAAAAAAAA==";
    /// An Apple Music song link.
    pub const APPLE: &str = "QAACeQMAF05ldmVyIEdvbm5hIEdpdmUgWW91IFVwAAtSaWNrIEFzdGxleQAAAAAAA0JFAAoxNTU5ODg1NDIxAAEAUGh0dHBzOi8vbXVzaWMuYXBwbGUuY29tL3VzL2FsYnVtL25ldmVyLWdvbm5hLWdpdmUteW91LXVwLzE1NTk4ODU0MjA/aT0xNTU5ODg1NDIxAQCEaHR0cHM6Ly9pczEtc3NsLm16c3RhdGljLmNvbS9pbWFnZS90aHVtYi9NdXNpYzEyNC92NC9jZS82ZC81Yi9jZTZkNWI0OC04YzM2LWI5OTAtM2I5Yy04MTg2MmZhZGI0NTkvMDg1OTM4MTE1NzY5NC5qcGcvMTUwMHgxNTAwYmIuanBnAQAMR0JBUkw5MzAwMTM1AAphcHBsZW11c2ljAQAaV2hlbmV2ZXIgWW91IE5lZWQgU29tZWJvZHkBAENodHRwczovL211c2ljLmFwcGxlLmNvbS91cy9hbGJ1bS9uZXZlci1nb25uYS1naXZlLXlvdS11cC8xNTU5ODg1NDIwAAEA12h0dHBzOi8vaXMxLXNzbC5tenN0YXRpYy5jb20vaW1hZ2UvdGh1bWIvQU1DQXJ0aXN0SW1hZ2VzMjExL3Y0LzY1LzFiL2EyLzY1MWJhMjI0LWYzYWEtZDNiYi0zNmRmLTY1YmM0YTFjMGE2ZC9hbWlfVTAwM2FpZGVudGl0eV9VMDAzYThiOGEwNGM5YTVjMGU1MzNkZDAyOTA2ZTgyZjA3YzBmLTIwMjYtMDktMjJUMDktMzAtMDkuMjQ5Wl9jcm9wcGVkLnBuZy82NjZ4NjY2YmIuanBnAAAAAAAAAAAAAA==";
    /// First result of an `scsearch:`.
    pub const SOUNDCLOUD: &str = "QAABXwMAK0NoaWxsIFN0dWR5IEJlYXRzIC0gTG9maSBIaXAgSG9wIE1peCBbMjAxOF0ADW5pZ2VsZGVsdmllcm8AAAAAAG3gqABxQTpodHRwczovL2FwaS12Mi5zb3VuZGNsb3VkLmNvbS9tZWRpYS9zb3VuZGNsb3VkOnRyYWNrczo0MTc0NzQzNjAvNWE5ZGFhY2MtZTJjNi00YTc5LTlmMTAtYTYwYjA3YjcxYzAxL3N0cmVhbS9obHMAAQBMaHR0cHM6Ly9zb3VuZGNsb3VkLmNvbS9uaWdlbGRlbHZpZXJvL2NoaWxsLXN0dWR5LWJlYXRzLWxvZmktaGlwLWhvcC1taXgtMjAxOAEAP2h0dHBzOi8vaTEuc25kY2RuLmNvbS9hcnR3b3Jrcy0wMDAzMjE1MjQwMTYtancxMThmLW9yaWdpbmFsLmpwZwAACnNvdW5kY2xvdWQAAAAAAAAAAA==";

    #[test]
    fn lavasrc_fields_are_read_from_tracks_lavalink_made() {
        let track = decode(SPOTIFY).unwrap();
        let expected = Extra {
            album_name: Some("Whenever You Need Somebody".into()),
            album_url: Some("https://open.spotify.com/album/6eUW0wxWtzkFdaEFsTJto6".into()),
            artist_url: Some("https://open.spotify.com/artist/0gxyHStUsqpMadRV0Di1Qt".into()),
            artist_artwork_url: None,
            preview_url: None,
            is_preview: false,
        };
        assert_eq!(Extra::read(&track.details), Some(expected));

        let apple = Extra::read(&decode(APPLE).unwrap().details).unwrap();
        assert_eq!(apple.artist_url, None);
        assert!(apple.artist_artwork_url.unwrap().starts_with("https://is1-ssl.mzstatic.com/"));
    }

    #[test]
    fn lavasrc_fields_are_written_as_lavalink_writes_them() {
        for encoded in [SPOTIFY, APPLE] {
            let track = decode(encoded).unwrap();
            assert_eq!(Extra::read(&track.details).unwrap().details(), track.details);
        }
    }

    #[test]
    fn details_of_another_kind_are_not_lavasrc_fields() {
        assert_eq!(Extra::read(b""), None);
        assert_eq!(Extra::read(b"\x00\x03ogg"), None);
        assert_eq!(Extra::read(&decode(SOUNDCLOUD).unwrap().details), None);
        let mut longer = Extra::default().details();
        longer.push(0);
        assert_eq!(Extra::read(&longer), None);
    }

    /// The example from Lavalink's docs (version 2).
    pub const RICK: &str = "QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAADlJpY2tBc3RsZXlWRVZPAAAAAAADPCAAC2RRdzR3OVdnWGNRAAEAK2h0dHBzOi8vd3d3LnlvdXR1YmUuY29tL3dhdGNoP3Y9ZFF3NHc5V2dYY1EAB3lvdXR1YmUAAAAAAAAAAA==";

    fn sample() -> Track {
        Track {
            info: TrackInfo {
                identifier: "abc".into(),
                is_seekable: true,
                author: "someone".into(),
                length: 61_000,
                is_stream: false,
                position: 1500,
                title: "a\u{1F3B5}b".into(),
                uri: Some("https://example.com/abc".into()),
                artwork_url: Some("https://example.com/abc.jpg".into()),
                isrc: Some("USRC17607839".into()),
                source_name: "spotify".into(),
            },
            // album name "abc", then an empty field
            details: vec![1, 0, 3, b'a', b'b', b'c', 0],
        }
    }

    #[test]
    fn decodes_lavalink_v2() {
        let t = decode(RICK).unwrap();
        assert_eq!(t.info.title, "Rick Astley - Never Gonna Give You Up");
        assert_eq!(t.info.author, "RickAstleyVEVO");
        assert_eq!(t.info.length, 212_000);
        assert_eq!(t.info.identifier, "dQw4w9WgXcQ");
        assert_eq!(t.info.uri.as_deref(), Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert_eq!(t.info.source_name, "youtube");
        assert_eq!(t.info.position, 0);
        assert!(!t.info.is_stream && t.info.is_seekable);
        assert!(t.info.artwork_url.is_none() && t.info.isrc.is_none() && t.details.is_empty());
    }

    #[test]
    fn v3_round_trips_with_details_and_emoji() {
        let track = sample();
        let encoded = encode(&track);
        assert_eq!(decode(&encoded).unwrap(), track);
        assert_eq!(encode(&decode(&encoded).unwrap()), encoded);
    }

    #[test]
    fn writes_version_3_with_the_versioned_flag() {
        let bytes = STANDARD.decode(encode(&sample())).unwrap();
        assert_eq!(bytes[0] >> 6, 1);
        assert_eq!(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) & 0x3FFF_FFFF, bytes.len() as u32 - 4);
        assert_eq!(bytes[4], 3);
    }

    #[test]
    fn a_v2_track_is_rewritten_as_v3_like_lavalink_does() {
        let again = decode(&encode(&decode(RICK).unwrap())).unwrap();
        assert_eq!(again, decode(RICK).unwrap());
    }

    #[test]
    fn emoji_is_written_as_java_modified_utf8() {
        // Java writes U+1F3B5 as two 3-byte surrogates, not as 4-byte UTF-8
        let bytes = STANDARD.decode(encode(&sample())).unwrap();
        assert!(bytes.windows(2).any(|w| w == [0xED, 0xA0]));
        assert!(!bytes.contains(&0xF0));
    }

    #[test]
    fn a_stream_is_not_seekable() {
        let mut track = sample();
        track.info.is_stream = true;
        track.info.is_seekable = false;
        assert_eq!(decode(&encode(&track)).unwrap(), track);
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        for s in ["", "!!!", "QAAA", "AAAAAA==", "QAAAjQIAJVJpY2s="] {
            assert!(decode(s).is_err(), "{s:?} decoded");
        }
    }

    #[test]
    fn length_longer_than_body_is_an_error() {
        let mut bytes = STANDARD.decode(RICK).unwrap();
        bytes[3] = 0xFF; // claims 255 bytes of body, 141 follow
        assert!(decode(&STANDARD.encode(&bytes)).is_err());
    }

    #[test]
    fn every_truncation_is_an_error_not_a_panic() {
        let track = sample();
        let bytes = STANDARD.decode(encode(&track)).unwrap();
        // details are opaque, so a cut in there only shows once the position is cut too
        for cut in 0..bytes.len() - track.details.len() {
            let mut short = bytes[..cut].to_vec();
            if cut >= 4 {
                // fix the length so the parser sees the cut
                let len = (cut as u32 - 4) | 1 << 30;
                short[..4].copy_from_slice(&len.to_be_bytes());
            }
            assert!(decode(&STANDARD.encode(&short)).is_err(), "cut at {cut} decoded");
        }
    }

    /// Tracks stored by a real Lavalink have to keep working.
    #[test]
    fn every_stored_track_round_trips() {
        let stored = include_str!("../tests/fixtures/tracks.txt");
        let lines: Vec<&str> = stored.lines().filter(|line| !line.starts_with('#') && !line.is_empty()).collect();
        assert!(lines.len() >= 9, "{} tracks", lines.len());
        for line in lines {
            let track = decode(line).unwrap_or_else(|e| panic!("{line}: {e:?}"));
            assert_eq!(encode(&track), line, "{}", track.info.title);
        }
    }

    #[test]
    fn stored_tracks_keep_what_lavalink_wrote() {
        let stored = include_str!("../tests/fixtures/tracks.txt");
        let tracks: Vec<Track> =
            stored.lines().filter(|line| line.starts_with('Q')).map(|l| decode(l).unwrap()).collect();
        let ogg = tracks.iter().find(|track| track.info.identifier.ends_with("/c.ogg")).unwrap();
        assert_eq!(ogg.info.title, "T\u{f6}n \u{ef}n Ogg \u{2013} \u{fc}n\u{ef}c\u{f6}d\u{e9}");
        assert_eq!(ogg.details, b"\x00\x03ogg");
        let live = tracks.iter().find(|track| track.info.identifier.ends_with("/i.aac")).unwrap();
        assert!(live.info.is_stream && !live.info.is_seekable);
        assert_eq!(live.info.length, i64::MAX as u64);
    }
}
