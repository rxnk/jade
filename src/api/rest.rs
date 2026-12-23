//! REST handlers.

use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use super::{
    AppState, LAVALINK_VERSION, error,
    model::{LoadResponse, PlayerJson, TrackJson, UpdatePlayer},
};
use crate::{
    audio::filters::{self, Filters},
    lyrics,
    player::{MAX_CROSSFADE_MS, Player},
    session::Session,
    source::LoadResult,
    track::{self, TrackInfo},
};

pub async fn info(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({
        "version": {"semver": LAVALINK_VERSION, "major": 4, "minor": 2, "patch": 2, "preRelease": ""},
        "buildTime": 0,
        "git": {"branch": "main", "commit": "unknown", "commitTime": 0},
        "jvm": "none",
        "lavaplayer": concat!("jade/", env!("CARGO_PKG_VERSION")),
        "sourceManagers": state.sources.names(),
        "filters": filters::NAMES,
        "plugins": [],
        "crossfade": true,
    }))
}

pub async fn stats(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(stats_json(&state))
}

/// Also sent over the websocket as the `stats` op.
pub fn stats_json(state: &AppState) -> Value {
    let uptime = state.started.elapsed();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let proc = |path: &str| std::fs::read_to_string(path).unwrap_or_default();

    // total and resident pages, 4 KiB each
    let used = proc("/proc/self/statm").split(' ').nth(1).and_then(|p| p.parse::<u64>().ok()).unwrap_or(0) * 4096;
    let meminfo = proc("/proc/meminfo");
    let kib = |key: &str| {
        let line = meminfo.lines().find(|l| l.starts_with(key)).unwrap_or_default();
        line.split_whitespace().nth(1).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 1024
    };
    let load = proc("/proc/loadavg").split(' ').next().and_then(|n| n.parse::<f64>().ok()).unwrap_or(0.0);
    // fields 14 and 15 are user and system time in 1/100 s, counting from after the name
    let stat = proc("/proc/self/stat");
    let ticks: u64 = stat
        .rsplit(')')
        .next()
        .unwrap_or_default()
        .split(' ')
        .skip(12)
        .take(2)
        .filter_map(|n| n.parse::<u64>().ok())
        .sum();
    let (players, playing) = state.sessions.player_counts();
    // usage over the last minute, or the average since start until we have that
    let usage = state.metrics.latest();
    let since_start = ticks as f64 / 100.0 / uptime.as_secs_f64().max(1.0) / cores as f64;
    let own = usage.as_ref().map_or(since_start, |usage| usage.process / cores as f64);
    let load = usage.as_ref().map_or(load / cores as f64, |usage| usage.machine);
    // Lavalink reports these per player per minute, and a full minute is 3000 frames
    let frames = usage.filter(|_| playing > 0).map(|usage| {
        let (sent, nulled) = (usage.sent_per_minute / playing as u64, usage.nulled_per_minute / playing as u64);
        json!({"sent": sent, "nulled": nulled, "deficit": 3000 - sent.min(3000) as i64 - nulled.min(3000) as i64})
    });
    json!({
        "players": players,
        "playingPlayers": playing,
        "uptime": uptime.as_millis() as u64,
        "memory": {"free": kib("MemAvailable:"), "used": used, "allocated": used, "reservable": kib("MemTotal:")},
        "cpu": {"cores": cores, "systemLoad": load.clamp(0.0, 1.0), "lavalinkLoad": own.clamp(0.0, 1.0)},
        "frameStats": frames,
    })
}

pub async fn load_tracks(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(identifier) = query.get("identifier") else {
        return error(StatusCode::BAD_REQUEST, "Required parameter 'identifier' is not present.", uri.path());
    };
    let started = std::time::Instant::now();
    let result = state.sources.load(identifier).await;
    let (kind, tracks) = match &result {
        LoadResult::Track(_) => ("track", 1),
        LoadResult::Playlist { tracks, .. } => ("playlist", tracks.len()),
        LoadResult::Search(tracks) => ("search", tracks.len()),
        LoadResult::Empty => ("empty", 0),
        LoadResult::Error(_) => ("error", 0),
    };
    let ms = started.elapsed().as_millis() as u64;
    match &result {
        LoadResult::Error(failure) => {
            tracing::warn!(kind, ms, identifier, error = failure.message, cause = failure.cause, "loaded");
        }
        _ => tracing::info!(kind, tracks, ms, identifier, "loaded"),
    }
    // The first result is probably what gets played, so find its stream now
    match &result {
        LoadResult::Track(track) => state.sources.resolve_ahead(&track.info),
        LoadResult::Search(tracks) if !tracks.is_empty() => state.sources.resolve_ahead(&tracks[0].info),
        _ => {}
    }
    Json(LoadResponse::from(result)).into_response()
}

pub async fn decode_track(uri: Uri, Query(query): Query<HashMap<String, String>>) -> Response {
    let Some(encoded) = query.get("encodedTrack") else {
        return error(StatusCode::BAD_REQUEST, "No track to decode provided", uri.path());
    };
    match track::decode(encoded) {
        Ok(track) => Json(TrackJson::new(&track, json!({}))).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &e.to_string(), uri.path()),
    }
}

pub async fn decode_tracks(uri: Uri, body: Bytes) -> Response {
    let Ok(encoded) = serde_json::from_slice::<Vec<String>>(&body) else {
        return error(StatusCode::BAD_REQUEST, "the body must be a JSON array of strings", uri.path());
    };
    if encoded.is_empty() {
        return error(StatusCode::BAD_REQUEST, "No tracks to decode provided", uri.path());
    }
    let tracks: Result<Vec<_>, _> = encoded.iter().map(|e| track::decode(e)).collect();
    match tracks {
        Ok(tracks) => Json(tracks.iter().map(|t| TrackJson::new(t, json!({}))).collect::<Vec<_>>()).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, &e.to_string(), uri.path()),
    }
}

pub async fn update_session(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let Some(session) = state.sessions.get(&id) else {
        return error(StatusCode::NOT_FOUND, "Session not found", uri.path());
    };
    let Ok(update) = serde_json::from_slice::<Value>(&body) else {
        return error(StatusCode::BAD_REQUEST, "the body must be a JSON object", uri.path());
    };
    let (mut resuming, mut timeout) = session.resuming();
    if let Some(value) = update.get("resuming").and_then(Value::as_bool) {
        resuming = value;
    }
    if let Some(seconds) = update.get("timeout").and_then(Value::as_u64) {
        timeout = Duration::from_secs(seconds);
    }
    session.set_resuming(resuming, timeout);
    Json(json!({"resuming": resuming, "timeout": timeout.as_secs()})).into_response()
}

pub async fn not_found(method: Method, uri: Uri) -> Response {
    error(StatusCode::NOT_FOUND, &format!("No endpoint {method} {}.", uri.path()), uri.path())
}

fn named(state: &AppState, uri: &Uri, session: &str, guild: &str) -> Result<(Arc<Session>, u64), Response> {
    let session = state.sessions.get(session);
    let session = session.ok_or_else(|| error(StatusCode::NOT_FOUND, "Session not found", uri.path()))?;
    let guild = guild.parse::<u64>();
    Ok((session, guild.map_err(|_| error(StatusCode::BAD_REQUEST, "the guild id must be a number", uri.path()))?))
}

pub async fn players(State(state): State<Arc<AppState>>, uri: Uri, Path(session): Path<String>) -> Response {
    let Some(session) = state.sessions.get(&session) else {
        return error(StatusCode::NOT_FOUND, "Session not found", uri.path());
    };
    Json(session.players().iter().map(|player| player.snapshot()).collect::<Vec<PlayerJson>>()).into_response()
}

pub async fn player(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Path((session, guild)): Path<(String, String)>,
) -> Response {
    let (session, guild_id) = match named(&state, &uri, &session, &guild) {
        Ok(named) => named,
        Err(response) => return response,
    };
    match session.player(guild_id) {
        Some(player) => Json(player.snapshot()).into_response(),
        None => error(StatusCode::NOT_FOUND, "Player not found", uri.path()),
    }
}

async fn lyrics_of(info: &TrackInfo, uri: &Uri) -> Response {
    match lyrics::of(info).await {
        Ok(Some(lyrics)) => Json(lyrics).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(cause) => {
            tracing::warn!(cause, "lrclib did not answer");
            error(StatusCode::BAD_GATEWAY, "The lyrics library did not answer", uri.path())
        }
    }
}

pub async fn lyrics(uri: Uri, Query(query): Query<HashMap<String, String>>) -> Response {
    match query.get("track").map(|encoded| track::decode(encoded)) {
        Some(Ok(track)) => lyrics_of(&track.info, &uri).await,
        Some(Err(e)) => error(StatusCode::BAD_REQUEST, &e.to_string(), uri.path()),
        None => error(StatusCode::BAD_REQUEST, "Required parameter 'track' is not present.", uri.path()),
    }
}

pub async fn player_lyrics(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Path((session, guild)): Path<(String, String)>,
) -> Response {
    let (session, guild_id) = match named(&state, &uri, &session, &guild) {
        Ok(named) => named,
        Err(response) => return response,
    };
    match session.player(guild_id).and_then(|player| player.track()) {
        Some(info) => lyrics_of(&info, &uri).await,
        None => error(StatusCode::NOT_FOUND, "Not currently playing anything", uri.path()),
    }
}

/// The looping video Apple Music has for some covers.
pub async fn motion(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let (Some(title), Some(artist)) = (query.get("title"), query.get("artist")) else {
        return error(StatusCode::BAD_REQUEST, "Required parameters 'title' and 'artist' are not present.", uri.path());
    };
    match state.apple.motion(title, artist).await {
        Ok(Some(url)) => Json(json!({"url": url})).into_response(),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(failure) => {
            tracing::warn!(cause = failure.cause, "no answer about a motion cover");
            error(StatusCode::BAD_GATEWAY, &failure.message, uri.path())
        }
    }
}

pub async fn update_player(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Path((session, guild)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let (session, guild_id) = match named(&state, &uri, &session, &guild) {
        Ok(named) => named,
        Err(response) => return response,
    };
    let bad = |message: &str| error(StatusCode::BAD_REQUEST, message, uri.path());
    let update = match serde_json::from_slice::<UpdatePlayer>(&body) {
        Ok(update) => update,
        Err(e) => return bad(&e.to_string()),
    };

    // Validate everything before touching the player
    let (encoded, user_data) = update.track.map(|track| (track.encoded, track.user_data)).unwrap_or_default();
    let track = match encoded {
        Some(Some(encoded)) => match track::decode(&encoded) {
            Ok(track) => Some(Some(track)),
            Err(e) => return bad(&e.to_string()),
        },
        Some(None) => Some(None),
        None => None,
    };
    let (next, next_user_data) = update.next_track.map(|next| (next.encoded, next.user_data)).unwrap_or_default();
    let next = match next {
        Some(Some(encoded)) => match track::decode(&encoded) {
            Ok(track) => Some(Some(track)),
            Err(e) => return bad(&format!("nextTrack: {e}")),
        },
        Some(None) => Some(None),
        None => None,
    };
    if update.crossfade_ms.is_some_and(|ms| ms > MAX_CROSSFADE_MS) {
        return bad("crossfadeMs is 0 to 15000");
    }
    if update.end_time == Some(Some(0)) {
        return bad("End time must be greater than 0");
    }
    if let Some(Err(e)) = update.filters.as_ref().map(Filters::parse) {
        return bad(&e);
    }
    if let Some(voice) = &update.voice {
        let channel = voice.channel_id.as_deref().and_then(|id| id.parse::<u64>().ok());
        if voice.token.is_empty() || voice.endpoint.is_empty() || voice.session_id.is_empty() {
            return bad("voice needs token, endpoint and sessionId");
        }
        // DAVE is keyed by channel, so without one the connection can't work
        if channel.is_none_or(|id| id == 0) {
            return bad("voice needs channelId");
        }
    }

    let make = || {
        Player::new(guild_id, session.user_id(), state.sources.clone(), session.clone(), state.config.update_interval)
    };
    let Some(player) = session.player_or(guild_id, make) else {
        return error(StatusCode::NOT_FOUND, "Session not found", uri.path());
    };
    // Lavalink clamps to 1000 too
    player.update(update.volume.map(|volume| volume.min(1000)), update.paused, update.filters);
    if let Some(voice) = update.voice {
        player.set_voice(voice);
    }
    // before the track, so a skip in the same patch already fades
    if let Some(ms) = update.crossfade_ms {
        player.set_crossfade(ms);
    }
    if let Some(bitrate) = update.bitrate {
        player.set_bitrate(bitrate);
    }
    let loads = track.is_some();
    match track {
        Some(Some(track)) => {
            let no_replace = query.get("noReplace").is_some_and(|value| value == "true");
            player.play(track, user_data.unwrap_or_else(|| json!({})), no_replace);
        }
        Some(None) => player.stop(),
        None => {}
    }
    // Clients send position 0 along with every track, so it only counts as a seek on its own
    if let Some(position) = update.position.filter(|position| *position > 0 || !loads) {
        player.seek(position);
    }
    if let Some(end) = update.end_time {
        player.set_end(end);
    }
    // after the track, since loading one clears the next track
    if let Some(next) = next {
        player.set_next(next.map(|track| (track, next_user_data.unwrap_or_else(|| json!({})))));
    }
    Json(player.snapshot()).into_response()
}

pub async fn destroy_player(
    State(state): State<Arc<AppState>>,
    uri: Uri,
    Path((session, guild)): Path<(String, String)>,
) -> Response {
    let (session, guild_id) = match named(&state, &uri, &session, &guild) {
        Ok(named) => named,
        Err(response) => return response,
    };
    if let Some(player) = session.remove_player(guild_id) {
        player.destroy();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use crate::api::{
        AppState, router,
        tests::{apple, call, call_on, get, post},
    };
    use crate::{
        config::Config,
        player::tests::{a_track, never},
        session::Session,
        source::{Failure, LoadResult, Severity, Sources},
        track,
    };
    use axum::{Router, body::Body, http::StatusCode};
    use serde_json::{Value, json};

    const YOUTUBE: &str = "QAAAlAIALVRoZSBXZWVrbmQgLSBCbGluZGluZyBMaWdodHMgKE9mZmljaWFsIFZpZGVvKQANVGhlV2Vla25kVkVWTwAAAAAABANYAAs0TlJYeDZVOEFCUQABACtodHRwczovL3d3dy55b3V0dWJlLmNvbS93YXRjaD92PTROUlh4NlU4QUJRAAd5b3V0dWJlAAAAAAAAAAA=";

    async fn json_of(request: axum::http::Request<axum::body::Body>) -> (StatusCode, Value) {
        let (status, body) = call(request).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn info_has_every_key_wavelink_reads() {
        let (status, info) = json_of(get("/v4/info", Some("pw"))).await;
        assert_eq!(status, StatusCode::OK);
        let version = json!({"semver": "4.2.2", "major": 4, "minor": 2, "patch": 2, "preRelease": ""});
        assert_eq!(info["version"], version);
        assert_eq!((&info["version"]["major"], &info["version"]["minor"]), (&json!(4), &json!(2)));
        assert_eq!(info["sourceManagers"], json!(["youtube"]));
        assert_eq!(info["filters"].as_array().unwrap().len(), 13);
        assert_eq!(info["plugins"], json!([]));
        assert_eq!(info["crossfade"], true);
        for key in ["buildTime", "git", "jvm", "lavaplayer"] {
            assert!(!info[key].is_null(), "{key} missing");
        }
        for key in ["branch", "commit", "commitTime"] {
            assert!(!info["git"][key].is_null(), "git.{key} missing");
        }
    }

    #[tokio::test]
    async fn stats_has_lavalinks_shape() {
        let (status, stats) = json_of(get("/v4/stats", Some("pw"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&stats["players"], &stats["playingPlayers"]), (&json!(0), &json!(0)));
        assert!(stats["uptime"].is_u64());
        for key in ["free", "used", "allocated", "reservable"] {
            assert!(stats["memory"][key].is_u64(), "memory.{key}");
        }
        assert!(stats["cpu"]["cores"].as_u64().unwrap() >= 1);
        assert!(stats["cpu"]["systemLoad"].is_f64() && stats["cpu"]["lavalinkLoad"].is_f64());
        assert!(stats.get("frameStats").unwrap().is_null());
    }

    #[tokio::test]
    async fn decodetrack_returns_the_track() {
        let (status, track) = json_of(get(&format!("/v4/decodetrack?encodedTrack={YOUTUBE}"), Some("pw"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(track["info"]["identifier"], "4NRXx6U8ABQ");
        assert_eq!(track["userData"], json!({}));
    }

    #[tokio::test]
    async fn decodetrack_rejects_a_bad_or_missing_string() {
        for path in ["/v4/decodetrack?encodedTrack=nope", "/v4/decodetrack"] {
            let (status, error) = json_of(get(path, Some("pw"))).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
            assert_eq!(error["status"], 400);
            assert_eq!(error["error"], "Bad Request");
            assert_eq!(error["path"], "/v4/decodetrack");
            assert!(error["timestamp"].is_u64() && error["message"].is_string());
        }
    }

    #[tokio::test]
    async fn decodetracks_returns_them_in_order() {
        let (status, tracks) = json_of(post("/v4/decodetracks", Some("pw"), json!([YOUTUBE, YOUTUBE]))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(tracks.as_array().unwrap().len(), 2);
        assert_eq!(tracks[1]["info"]["author"], "TheWeekndVEVO");
    }

    #[tokio::test]
    async fn decodetracks_with_no_tracks_is_400_as_lavalink_has_it() {
        let (status, error) = json_of(post("/v4/decodetracks", Some("pw"), json!([]))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["message"], "No tracks to decode provided");
    }

    #[tokio::test]
    async fn the_messages_for_a_missing_parameter_are_lavalinks() {
        let (status, error) = json_of(get("/v4/decodetrack", Some("pw"))).await;
        assert_eq!((status, &error["message"]), (StatusCode::BAD_REQUEST, &json!("No track to decode provided")));
        let (status, error) = json_of(get("/v4/loadtracks", Some("pw"))).await;
        let message = json!("Required parameter 'identifier' is not present.");
        assert_eq!((status, &error["message"]), (StatusCode::BAD_REQUEST, &message));
    }

    #[tokio::test]
    async fn decodetracks_rejects_a_bad_entry_or_body() {
        for body in [json!([YOUTUBE, "nope"]), json!({"a": 1})] {
            let (status, error) = json_of(post("/v4/decodetracks", Some("pw"), body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error["path"], "/v4/decodetracks");
        }
    }

    fn with_source(result: LoadResult) -> axum::Router {
        with_fake(result, "fake").0
    }

    /// A router with one fake source, plus how many streams were asked of it.
    fn with_fake(result: LoadResult, name: &'static str) -> (axum::Router, Arc<std::sync::atomic::AtomicUsize>) {
        use crate::source::{
            Sources,
            tests::{Fake, stream},
        };
        let streamed = Arc::default();
        let fake = Fake { name, prefix: "fake:", result, stream: Ok(stream("u")), streamed: Arc::clone(&streamed) };
        let config = crate::config::Config::from_env(|k| (k == "JADE_PASSWORD").then(|| "pw".to_string())).unwrap();
        (router(Arc::new(AppState::with_sources(config, Sources::new(vec![Arc::new(fake)]), apple()))), streamed)
    }

    #[tokio::test]
    async fn loadtracks_resolves_ahead_the_stream_of_the_track_most_likely_played() {
        let song = crate::track::decode(YOUTUBE).unwrap();
        let playlist = LoadResult::Playlist {
            name: "mix".into(),
            selected: 0,
            tracks: vec![song.clone()],
            plugin_info: json!({}),
        };
        // a playlist shouldn't resolve anything
        let cases = [
            (LoadResult::Search(vec![song.clone(), song.clone()]), 1),
            (LoadResult::Track(song.clone()), 1),
            (playlist, 0),
            (LoadResult::Empty, 0),
        ];
        for (result, expected) in cases {
            let kind = format!("{result:?}").chars().take(12).collect::<String>();
            let (router, streamed) = with_fake(result, "youtube");
            crate::api::tests::call_on(router, get("/v4/loadtracks?identifier=fake:x", Some("pw"))).await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(streamed.load(std::sync::atomic::Ordering::SeqCst), expected, "{kind}");
        }
    }

    async fn load(result: LoadResult) -> Value {
        let request = get("/v4/loadtracks?identifier=fake:x", Some("pw"));
        let (status, body) = crate::api::tests::call_on(with_source(result), request).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_str(&body).unwrap()
    }

    #[tokio::test]
    async fn loadtracks_answers_in_lavalinks_five_shapes() {
        let song = crate::track::decode(YOUTUBE).unwrap();

        let track = load(LoadResult::Track(song.clone())).await;
        assert_eq!(
            (&track["loadType"], &track["data"]["info"]["identifier"]),
            (&json!("track"), &json!("4NRXx6U8ABQ"))
        );

        let search = load(LoadResult::Search(vec![song.clone(), song.clone()])).await;
        assert_eq!((&search["loadType"], search["data"].as_array().unwrap().len()), (&json!("search"), 2));

        let playlist = load(LoadResult::Playlist {
            name: "mix".into(),
            selected: 1,
            tracks: vec![song.clone(), song],
            plugin_info: json!({}),
        })
        .await;
        assert_eq!(playlist["loadType"], "playlist");
        assert_eq!(playlist["data"]["info"], json!({"name": "mix", "selectedTrack": 1}));
        assert_eq!(playlist["data"]["tracks"].as_array().unwrap().len(), 2);

        assert_eq!(load(LoadResult::Empty).await, json!({"loadType": "empty", "data": null}));

        let failure = Failure::new(Severity::Suspicious, "refused", "403");
        assert_eq!(
            load(LoadResult::Error(failure)).await,
            json!({"loadType": "error", "data": {
                "message": "refused", "severity": "suspicious", "cause": "403", "causeStackTrace": "403"
            }})
        );
    }

    #[tokio::test]
    async fn loadtracks_is_empty_for_an_identifier_no_source_claims() {
        let (status, body) = json_of(get("/v4/loadtracks?identifier=plain%20words", Some("pw"))).await;
        assert_eq!((status, body), (StatusCode::OK, json!({"loadType": "empty", "data": null})));
    }

    #[tokio::test]
    async fn loadtracks_needs_an_identifier() {
        let (status, error) = json_of(get("/v4/loadtracks", Some("pw"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["path"], "/v4/loadtracks");
    }

    #[tokio::test]
    async fn info_lists_the_sources_jade_has() {
        let request = get("/v4/info", Some("pw"));
        let (_, body) = crate::api::tests::call_on(with_source(LoadResult::Empty), request).await;
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["sourceManagers"], json!(["fake"]));
    }

    #[tokio::test]
    async fn an_unknown_route_is_a_404_error_body() {
        let (status, error) = json_of(get("/v4/nothing/here", Some("pw"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!((&error["status"], &error["error"]), (&json!(404), &json!("Not Found")));
        assert_eq!(error["path"], "/v4/nothing/here");
        assert_eq!(error["message"], "No endpoint GET /v4/nothing/here.");
        let (_, error) = json_of(post("/v4/nothing", Some("pw"), json!({}))).await;
        assert_eq!(error["message"], "No endpoint POST /v4/nothing.");
    }

    /// The fake source never resolves a stream.
    fn with_session() -> (Router, Arc<Session>) {
        let config = Config::from_env(|k| (k == "JADE_PASSWORD").then(|| "pw".to_string())).unwrap();
        let state = Arc::new(AppState::with_sources(config, Sources::new(vec![Arc::new(never(""))]), apple()));
        let session = state.sessions.create(1);
        session.attach();
        (router(state), session)
    }

    fn request(method: &str, path: &str, body: Value) -> axum::http::Request<Body> {
        let request = axum::http::Request::builder().method(method).uri(path).header("Authorization", "pw");
        request.header("Content-Type", "application/json").body(Body::from(body.to_string())).unwrap()
    }

    async fn send(router: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, body) = call_on(router.clone(), request(method, path, body)).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    fn encoded() -> String {
        track::encode(&a_track())
    }

    #[tokio::test]
    async fn patch_creates_the_player_and_returns_it() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        let body = json!({
            "track": {"encoded": encoded(), "userData": {"requester": 5}},
            "volume": 50, "paused": true, "filters": {"volume": 0.5}, "position": 0, "endTime": null,
        });
        let (status, player) = send(&router, "PATCH", &path, body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(player["guildId"], "7");
        assert_eq!(player["track"]["encoded"], encoded());
        assert_eq!(player["track"]["userData"], json!({"requester": 5}));
        assert_eq!((&player["volume"], &player["paused"]), (&json!(50), &json!(true)));
        assert_eq!(player["filters"], json!({"volume": 0.5}));
        assert_eq!(player["state"]["connected"], false);
        assert!(session.player(7).is_some());
    }

    #[tokio::test]
    async fn filters_that_cannot_be_read_are_refused_and_change_nothing() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        let body = json!({"volume": 50, "filters": {"equalizer": [{"band": 15, "gain": 0.1}]}});
        let (status, answer) = send(&router, "PATCH", &path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(answer["message"].as_str().unwrap().contains("band 15"), "{answer}");
        assert!(session.player(7).is_none());
    }

    #[tokio::test]
    async fn a_position_is_where_a_new_track_starts_or_where_the_loaded_one_goes() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        let (_, player) =
            send(&router, "PATCH", &path, json!({"track": {"encoded": encoded()}, "position": 400})).await;
        assert_eq!(player["state"]["position"], 400);
        let (status, player) = send(&router, "PATCH", &path, json!({"position": 700})).await;
        assert_eq!((status, &player["state"]["position"]), (StatusCode::OK, &json!(700)));
        assert_eq!(player["track"]["encoded"], encoded());
    }

    #[tokio::test]
    async fn a_patch_that_names_no_track_leaves_the_track_and_defaults_user_data() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        let (_, player) = send(&router, "PATCH", &path, json!({"track": {"encoded": encoded()}})).await;
        assert_eq!(player["track"]["userData"], json!({}));
        let (status, player) = send(&router, "PATCH", &path, json!({"volume": 20})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(player["track"]["encoded"], encoded());
        assert_eq!(player["volume"], 20);
    }

    #[tokio::test]
    async fn get_lists_the_sessions_players_and_gets_one() {
        let (router, session) = with_session();
        let players = format!("/v4/sessions/{}/players", session.id());
        assert_eq!(send(&router, "GET", &players, json!(null)).await, (StatusCode::OK, json!([])));

        send(&router, "PATCH", &format!("{players}/7"), json!({})).await;
        let (status, list) = send(&router, "GET", &players, json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["guildId"], "7");
        assert_eq!(list[0]["track"], Value::Null);

        let (status, one) = send(&router, "GET", &format!("{players}/7"), json!(null)).await;
        assert_eq!((status, &one["guildId"], &one["volume"]), (StatusCode::OK, &json!("7"), &json!(100)));
        let (status, error) = send(&router, "GET", &format!("{players}/8"), json!(null)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(error["path"], format!("{players}/8"));
        assert_eq!(error["error"], "Not Found");
    }

    #[tokio::test]
    async fn delete_destroys_the_player() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        send(&router, "PATCH", &path, json!({"track": {"encoded": encoded()}})).await;
        let player = session.player(7).unwrap();

        assert_eq!(send(&router, "DELETE", &path, json!(null)).await, (StatusCode::NO_CONTENT, Value::Null));
        assert_eq!(send(&router, "GET", &path, json!(null)).await.0, StatusCode::NOT_FOUND);
        assert_eq!(player.snapshot().track, None);
        // deleting a player that isn't there is fine in Lavalink
        assert_eq!(send(&router, "DELETE", &path, json!(null)).await.0, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn no_replace_keeps_the_loaded_track() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        send(&router, "PATCH", &path, json!({"track": {"encoded": encoded(), "userData": 1}})).await;
        let second = json!({"track": {"encoded": encoded(), "userData": 2}});
        let (_, player) = send(&router, "PATCH", &format!("{path}?noReplace=true"), second.clone()).await;
        assert_eq!(player["track"]["userData"], 1);
        let (_, player) = send(&router, "PATCH", &format!("{path}?noReplace=false"), second).await;
        assert_eq!(player["track"]["userData"], 2);
    }

    #[tokio::test]
    async fn a_null_track_stops_the_player() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        send(&router, "PATCH", &path, json!({"track": {"encoded": encoded()}})).await;
        let (status, player) = send(&router, "PATCH", &path, json!({"track": {"encoded": null}})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(player["track"], Value::Null);
    }

    #[tokio::test]
    async fn a_patch_jade_cannot_use_is_400_and_changes_nothing() {
        let (router, session) = with_session();
        let players = format!("/v4/sessions/{}/players", session.id());
        let path = format!("{players}/7");
        let voice = json!({"token": "t", "endpoint": "127.0.0.1:1", "sessionId": "s"});
        let bad = [
            json!({"track": {"encoded": "nope"}, "volume": 50}),
            json!({"volume": "loud"}),
            // no channel id
            json!({"voice": voice, "volume": 50}),
            json!({"voice": {"token": "", "endpoint": "e", "sessionId": "s", "channelId": "9"}}),
            json!({"crossfadeMs": 15001}),
            json!({"crossfadeMs": -1}),
            json!({"nextTrack": {"encoded": "nope"}, "volume": 50}),
            json!([1]),
        ];
        for body in bad {
            let (status, error) = send(&router, "PATCH", &path, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(error["path"], path, "{body}");
            assert!(error["message"].is_string(), "{body}");
        }
        assert_eq!(send(&router, "PATCH", &format!("{players}/seven"), json!({})).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(send(&router, "GET", &players, json!(null)).await.1, json!([]));
    }

    #[tokio::test]
    async fn a_patch_sets_the_crossfade_and_the_next_track_and_clears_it() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        let body = json!({"crossfadeMs": 3000, "nextTrack": {"encoded": encoded(), "userData": {"requester": 5}}});
        let (status, player) = send(&router, "PATCH", &path, body).await;
        assert_eq!((status, &player["crossfadeMs"]), (StatusCode::OK, &json!(3000)));
        assert_eq!(player["nextTrack"]["encoded"], encoded());
        assert_eq!(player["nextTrack"]["userData"], json!({"requester": 5}));

        let (_, player) = send(&router, "PATCH", &path, json!({"volume": 20})).await;
        assert_eq!((&player["crossfadeMs"], &player["nextTrack"]["encoded"]), (&json!(3000), &json!(encoded())));
        let (_, player) =
            send(&router, "PATCH", &path, json!({"nextTrack": {"encoded": null}, "crossfadeMs": 0})).await;
        assert_eq!((&player["crossfadeMs"], &player["nextTrack"]), (&json!(0), &Value::Null));

        // track and nextTrack in one patch: the next one has to survive
        let body = json!({"track": {"encoded": encoded()}, "nextTrack": {"encoded": encoded()}});
        let (_, player) = send(&router, "PATCH", &path, body).await;
        assert_eq!(player["nextTrack"]["encoded"], encoded());
        assert_eq!(player["nextTrack"]["userData"], json!({}));
    }

    #[tokio::test]
    async fn the_bitrate_follows_the_channel_but_never_below_the_default() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        for (channel, used) in [(384_000, 384_000), (64_000, 256_000), (999_000, 384_000)] {
            let (status, player) = send(&router, "PATCH", &path, json!({"bitrate": channel})).await;
            assert_eq!((status, &player["bitrate"]), (StatusCode::OK, &json!(used)));
        }
    }

    #[tokio::test]
    async fn a_volume_above_1000_is_1000_as_lavalink_has_it() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        let (status, player) = send(&router, "PATCH", &path, json!({"volume": 1001})).await;
        assert_eq!((status, &player["volume"]), (StatusCode::OK, &json!(1000)));
    }

    #[tokio::test]
    async fn a_patch_with_voice_connects_it_and_echoes_it() {
        let (router, session) = with_session();
        let path = format!("/v4/sessions/{}/players/7", session.id());
        // nothing listens there, the connection just fails in the background
        let voice = json!({"token": "t", "endpoint": "127.0.0.1:1", "sessionId": "s", "channelId": "9"});
        let (status, player) = send(&router, "PATCH", &path, json!({"voice": voice})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(player["voice"], voice);
        assert_eq!(player["state"]["connected"], false);
        // give songbird time to start its driver before the runtime goes away
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn player_routes_on_an_unknown_session_are_404() {
        let (router, _session) = with_session();
        for (method, path) in [
            ("GET", "/v4/sessions/nope/players"),
            ("GET", "/v4/sessions/nope/players/7"),
            ("PATCH", "/v4/sessions/nope/players/7"),
            ("DELETE", "/v4/sessions/nope/players/7"),
        ] {
            let (status, error) = send(&router, method, path, json!({})).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
            assert_eq!(error["message"], "Session not found", "{method} {path}");
        }
    }

    #[tokio::test]
    async fn stats_count_players_and_those_with_a_track() {
        let (router, session) = with_session();
        let players = format!("/v4/sessions/{}/players", session.id());
        send(&router, "PATCH", &format!("{players}/7"), json!({"track": {"encoded": encoded()}})).await;
        send(&router, "PATCH", &format!("{players}/8"), json!({})).await;
        let (_, stats) = send(&router, "GET", "/v4/stats", json!(null)).await;
        assert_eq!((&stats["players"], &stats["playingPlayers"]), (&json!(2), &json!(1)));
    }
}
