//! The JSON of the Lavalink v4 API.
//!
//! Lavalink sends missing values as `null`, so don't `skip_serializing_if` anything here.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::{
    source::{Failure, LoadResult},
    track::{self, Track},
};

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InfoJson {
    pub identifier: String,
    pub is_seekable: bool,
    pub author: String,
    pub length: u64,
    pub is_stream: bool,
    pub position: u64,
    pub title: String,
    pub uri: Option<String>,
    pub source_name: String,
    pub artwork_url: Option<String>,
    pub isrc: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrackJson {
    pub encoded: String,
    pub info: InfoJson,
    pub plugin_info: Value,
    pub user_data: Value,
}

impl TrackJson {
    pub fn new(track: &Track, user_data: Value) -> TrackJson {
        let i = track.info.clone();
        // lavaplayer stores the container it probed as a single string
        let plugin_info = match (i.source_name.as_str(), &track.details[..]) {
            ("http" | "local", [high, low, probe @ ..])
                if u16::from_be_bytes([*high, *low]) as usize == probe.len() =>
            {
                json!({"probeInfo": String::from_utf8_lossy(probe)})
            }
            // same field names as the LavaSrc plugin
            (source @ ("spotify" | "applemusic" | "deezer" | "tidal"), details) => match track::Extra::read(details) {
                Some(extra) => {
                    let mut shown = json!({
                        "albumName": extra.album_name,
                        "albumUrl": extra.album_url,
                        "previewUrl": extra.preview_url,
                        "isPreview": extra.is_preview,
                        "artistUrl": extra.artist_url,
                        "artistArtworkUrl": extra.artist_artwork_url,
                    });
                    if source == "spotify" {
                        shown["isLocal"] = json!(i.identifier == "local");
                    }
                    shown
                }
                None => json!({}),
            },
            _ => json!({}),
        };
        TrackJson {
            encoded: track::encode(track),
            info: InfoJson {
                identifier: i.identifier,
                is_seekable: i.is_seekable,
                author: i.author,
                length: i.length,
                is_stream: i.is_stream,
                position: i.position,
                title: i.title,
                uri: i.uri,
                source_name: i.source_name,
                artwork_url: i.artwork_url,
                isrc: i.isrc,
            },
            plugin_info,
            user_data,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ErrorBody {
    pub timestamp: u64,
    pub status: u16,
    pub error: String,
    pub message: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistInfoJson {
    pub name: String,
    pub selected_track: i32,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistJson {
    pub info: PlaylistInfoJson,
    pub plugin_info: Value,
    pub tracks: Vec<TrackJson>,
}

impl PlaylistJson {
    pub fn new(name: String, selected_track: i32, plugin_info: Value, tracks: Vec<TrackJson>) -> PlaylistJson {
        PlaylistJson { info: PlaylistInfoJson { name, selected_track }, plugin_info, tracks }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ExceptionJson {
    pub message: Option<String>,
    /// `common`, `suspicious` or `fault`.
    pub severity: &'static str,
    pub cause: String,
    /// A Java stack trace in Lavalink. We don't have one, so the cause goes here again.
    #[serde(rename = "causeStackTrace")]
    pub cause_stack_trace: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "loadType", content = "data", rename_all = "camelCase")]
pub enum LoadResponse {
    Track(TrackJson),
    Playlist(PlaylistJson),
    Search(Vec<TrackJson>),
    /// `"data": null`
    Empty(()),
    Error(ExceptionJson),
}

impl From<LoadResult> for LoadResponse {
    fn from(result: LoadResult) -> LoadResponse {
        let json = |tracks: Vec<Track>| tracks.iter().map(|t| TrackJson::new(t, json!({}))).collect();
        match result {
            LoadResult::Track(track) => LoadResponse::Track(TrackJson::new(&track, json!({}))),
            LoadResult::Playlist { name, selected, tracks, plugin_info } => {
                LoadResponse::Playlist(PlaylistJson::new(name, selected, plugin_info, json(tracks)))
            }
            LoadResult::Search(tracks) => LoadResponse::Search(json(tracks)),
            LoadResult::Empty => LoadResponse::Empty(()),
            LoadResult::Error(failure) => LoadResponse::Error(ExceptionJson::from(&failure)),
        }
    }
}

impl From<&Failure> for ExceptionJson {
    fn from(failure: &Failure) -> ExceptionJson {
        ExceptionJson {
            message: Some(failure.message.clone()),
            severity: failure.severity.as_str(),
            cause: failure.cause.clone(),
            cause_stack_trace: failure.cause.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct StateJson {
    /// Unix time in milliseconds.
    pub time: u64,
    pub position: u64,
    pub connected: bool,
    /// In ms, -1 if unknown or not connected.
    pub ping: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VoiceJson {
    pub token: String,
    pub endpoint: String,
    pub session_id: String,
    #[serde(default)]
    pub channel_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlayerJson {
    pub guild_id: String,
    pub track: Option<TrackJson>,
    pub volume: u16,
    pub paused: bool,
    pub state: StateJson,
    pub voice: VoiceJson,
    pub filters: Value,
    /// Not in Lavalink: crossfade, encoder bitrate and the queued next track.
    pub crossfade_ms: u64,
    pub bitrate: i32,
    pub next_track: Option<TrackJson>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePlayer {
    pub track: Option<UpdateTrack>,
    pub position: Option<u64>,
    /// `Some(None)` is an explicit `null` and clears the end time.
    #[serde(default, deserialize_with = "explicit_null")]
    pub end_time: Option<Option<u64>>,
    pub volume: Option<u16>,
    pub paused: Option<bool>,
    pub filters: Option<Value>,
    pub voice: Option<VoiceJson>,
    /// Not in Lavalink. 0 to 15000.
    pub crossfade_ms: Option<u64>,
    /// Not in Lavalink. Of the voice channel, in bit/s.
    pub bitrate: Option<i32>,
    /// Not in Lavalink. Plays when the current track ends, `encoded: null` clears it.
    pub next_track: Option<UpdateTrack>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTrack {
    /// Missing: keep the track. `Some(None)`: stop. `Some(Some(_))`: play.
    #[serde(default, deserialize_with = "explicit_null")]
    pub encoded: Option<Option<String>>,
    pub user_data: Option<Value>,
}

/// Use with `#[serde(default)]` to tell a missing key from a `null`.
fn explicit_null<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::track;
    use serde_json::json;

    const YOUTUBE: &str = "QAAAlAIALVRoZSBXZWVrbmQgLSBCbGluZGluZyBMaWdodHMgKE9mZmljaWFsIFZpZGVvKQANVGhlV2Vla25kVkVWTwAAAAAABANYAAs0TlJYeDZVOEFCUQABACtodHRwczovL3d3dy55b3V0dWJlLmNvbS93YXRjaD92PTROUlh4NlU4QUJRAAd5b3V0dWJlAAAAAAAAAAA=";

    fn song() -> TrackJson {
        TrackJson::new(&track::decode(YOUTUBE).unwrap(), json!({"requester_id": 7}))
    }

    #[test]
    fn track_json_has_lavalinks_shape() {
        let t = track::decode(YOUTUBE).unwrap();
        assert_eq!(
            serde_json::to_value(song()).unwrap(),
            json!({
                "encoded": track::encode(&t),
                "info": {
                    "identifier": "4NRXx6U8ABQ",
                    "isSeekable": true,
                    "author": "TheWeekndVEVO",
                    "length": 263000,
                    "isStream": false,
                    "position": 0,
                    "title": "The Weeknd - Blinding Lights (Official Video)",
                    "uri": "https://www.youtube.com/watch?v=4NRXx6U8ABQ",
                    "artworkUrl": null,
                    "isrc": null,
                    "sourceName": "youtube"
                },
                "pluginInfo": {},
                "userData": {"requester_id": 7}
            })
        );
    }

    #[test]
    fn a_spotify_or_apple_music_track_shows_the_fields_lavasrc_shows() {
        let shown =
            |encoded| serde_json::to_value(TrackJson::new(&track::decode(encoded).unwrap(), json!({}))).unwrap();
        // from a real Lavalink
        let spotify = json!({"albumName": "After Hours", "albumUrl": "https://open.spotify.com/album/4yP0hdKOZPNshxUOjY0cZj", "previewUrl": null, "isPreview": false, "artistUrl": "https://open.spotify.com/artist/1Xyo4u8uXC1ZmMpatF05PJ", "artistArtworkUrl": null, "isLocal": false});
        assert_eq!(shown(track::tests::SPOTIFY)["pluginInfo"], spotify);
        let apple = shown(track::tests::APPLE);
        assert_eq!(apple["pluginInfo"]["albumName"], "After Hours");
        assert_eq!(apple["pluginInfo"]["albumUrl"], "https://music.apple.com/us/album/blinding-lights/1499378108");
        assert_eq!(apple["pluginInfo"]["isPreview"], false);
        assert_eq!(apple["pluginInfo"].as_object().unwrap().len(), 6, "Apple Music tracks have no isLocal");
        assert_eq!(shown(track::tests::SOUNDCLOUD)["pluginInfo"], json!({}));
    }

    #[test]
    fn a_playlist_carries_what_its_source_says_about_it() {
        let about = json!({"type": "album", "url": "https://open.spotify.com/album/x", "artworkUrl": null, "author": "a", "totalTracks": 1});
        let result =
            LoadResult::Playlist { name: "n".into(), selected: -1, tracks: vec![], plugin_info: about.clone() };
        let json = serde_json::to_value(LoadResponse::from(result)).unwrap();
        assert_eq!(json["data"]["pluginInfo"], about);
        assert_eq!(json["data"]["info"], json!({"name": "n", "selectedTrack": -1}));
    }

    /// Compared byte for byte with Lavalink 4.2.2, key order included.
    #[test]
    fn a_track_is_written_as_lavalink_writes_it() {
        let encoded = "QAAAZgMABFRvbmUABGphZGUAAAAAAAAH0AAbaHR0cDovLzEyNy4wLjAuMToxL3RvbmUubXAzAAEAG2h0dHA6Ly8xMjcuMC4wLjE6MS90b25lLm1wMwAAAARodHRwAANtcDMAAAAAAAAAAA==";
        let lavalink = r#"{"encoded":"QAAAZgMABFRvbmUABGphZGUAAAAAAAAH0AAbaHR0cDovLzEyNy4wLjAuMToxL3RvbmUubXAzAAEAG2h0dHA6Ly8xMjcuMC4wLjE6MS90b25lLm1wMwAAAARodHRwAANtcDMAAAAAAAAAAA==","info":{"identifier":"http://127.0.0.1:1/tone.mp3","isSeekable":true,"author":"jade","length":2000,"isStream":false,"position":0,"title":"Tone","uri":"http://127.0.0.1:1/tone.mp3","sourceName":"http","artworkUrl":null,"isrc":null},"pluginInfo":{"probeInfo":"mp3"},"userData":{}}"#;
        let track = track::decode(encoded).unwrap();
        assert_eq!(serde_json::to_string(&TrackJson::new(&track, json!({}))).unwrap(), lavalink);
    }

    #[test]
    fn load_response_shapes() {
        let v = |r: LoadResponse| serde_json::to_value(r).unwrap();
        assert_eq!(v(LoadResponse::Track(song()))["loadType"], "track");
        assert_eq!(v(LoadResponse::Track(song()))["data"]["info"]["identifier"], "4NRXx6U8ABQ");
        assert_eq!(v(LoadResponse::Search(vec![song()]))["loadType"], "search");
        assert_eq!(v(LoadResponse::Search(vec![song()]))["data"][0]["encoded"], song().encoded);
        assert_eq!(v(LoadResponse::Empty(())), json!({"loadType": "empty", "data": null}));
        assert_eq!(
            v(LoadResponse::Playlist(PlaylistJson::new("mix".into(), -1, json!({}), vec![]))),
            json!({"loadType": "playlist", "data": {
                "info": {"name": "mix", "selectedTrack": -1}, "pluginInfo": {}, "tracks": []
            }})
        );
        assert_eq!(
            v(LoadResponse::Error(ExceptionJson {
                message: Some("gone".into()),
                severity: "common",
                cause: "x".into(),
                cause_stack_trace: "x".into(),
            })),
            json!({"loadType": "error", "data": {
                "message": "gone", "severity": "common", "cause": "x", "causeStackTrace": "x"
            }})
        );
    }

    #[test]
    fn update_player_tells_absent_from_null() {
        let parse = |v: serde_json::Value| serde_json::from_value::<UpdatePlayer>(v).unwrap();
        assert!(parse(json!({})).track.is_none());
        assert_eq!(parse(json!({"track": {}})).track.unwrap().encoded, None);
        assert_eq!(parse(json!({"track": {"encoded": null}})).track.unwrap().encoded, Some(None));
        let play = parse(json!({"track": {"encoded": "abc", "userData": {"a": 1}}})).track.unwrap();
        assert_eq!(play.encoded, Some(Some("abc".into())));
        assert_eq!(play.user_data, Some(json!({"a": 1})));
        assert_eq!(parse(json!({"endTime": null})).end_time, Some(None));
        assert_eq!(parse(json!({"endTime": 5})).end_time, Some(Some(5)));
    }

    #[test]
    fn update_player_reads_every_standard_field() {
        let u: UpdatePlayer = serde_json::from_value(json!({
            "position": 1500, "volume": 80, "paused": true, "filters": {"volume": 1.0},
            "voice": {"token": "t", "endpoint": "e", "sessionId": "s", "channelId": "9"}
        }))
        .unwrap();
        assert_eq!((u.position, u.volume, u.paused), (Some(1500), Some(80), Some(true)));
        let voice = u.voice.unwrap();
        assert_eq!((voice.token.as_str(), voice.session_id.as_str()), ("t", "s"));
        assert_eq!(voice.channel_id.as_deref(), Some("9"));
    }

    #[test]
    fn player_json_has_lavalinks_shape() {
        let p = PlayerJson {
            guild_id: "42".into(),
            track: None,
            volume: 100,
            paused: false,
            state: StateJson { time: 1, position: 0, connected: false, ping: -1 },
            voice: VoiceJson::default(),
            filters: json!({}),
            crossfade_ms: 0,
            bitrate: 256_000,
            next_track: None,
        };
        assert_eq!(
            serde_json::to_value(p).unwrap(),
            json!({
                "guildId": "42", "track": null, "volume": 100, "paused": false,
                "state": {"time": 1, "position": 0, "connected": false, "ping": -1},
                "voice": {"token": "", "endpoint": "", "sessionId": "", "channelId": null},
                "filters": {},
                // ours
                "crossfadeMs": 0, "bitrate": 256000, "nextTrack": null
            })
        );
    }
}
