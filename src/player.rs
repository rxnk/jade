//! One guild's player.

use std::{
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicI32, Ordering::Relaxed},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    runtime::Handle,
    time::{Instant, interval_at},
};

use crate::{
    api::{
        model::{ExceptionJson, PlayerJson, StateJson, TrackJson, VoiceJson},
        now_ms,
    },
    audio::{
        FRAME_LEN, Frame, OPUS_SILENCE, Sound, analysis,
        deck::{Deck, DeckRead},
        filters::Filters,
        mix::{BassSwap, Limiter, crossfade, ramp},
    },
    lock,
    log::clock,
    metrics::count_frame,
    session::{Outgoing, Session},
    source::{Failure, Sources, Stream},
    track::{Track, TrackInfo},
    voice::{self, Voice},
};

const FRAME_MS: u64 = 20;
/// Decode 3 s ahead, about 1.2 MB per player.
const BUFFER_FRAMES: usize = 150;
/// Same as lavaplayer.
const STUCK_MS: u64 = 10_000;
const SILENCE: Frame = [0.0; FRAME_LEN];
/// Open the next track's stream this long before it's needed. Much earlier and the server would
/// close it on us.
const PRELOAD_MS: u64 = 10_000;
pub const MAX_CROSSFADE_MS: u64 = 15_000;
/// How much of the end we scan for where the sound stops, and how long before that the scan starts.
const OUTRO_MS: u64 = 20_000;
const SCOUT_LEAD_MS: u64 = 15_000;
/// Skip at most 10 s of quiet at the start of a track that fades in.
const INTRO_FRAMES: usize = 500;
/// 100 ms.
const SEEK_FADE_FRAMES: u64 = 5;

/// lavaplayer's volume curve. 100 leaves the audio alone.
fn volume_gain(volume: u16) -> f32 {
    match volume {
        100 => 1.0,
        0..=150 => (f32::from(volume) * 0.0079).tan(),
        _ => 2.4621 * f32::from(volume) / 150.0,
    }
}

fn filtered(deck: &mut Deck, filters: &Arc<Filters>) -> DeckRead {
    deck.set_filters(filters);
    deck.read()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EndReason {
    Finished,
    LoadFailed,
    /// Also used when the player is destroyed, like Lavalink does.
    Stopped,
    Replaced,
}

impl EndReason {
    fn as_str(self) -> &'static str {
        match self {
            EndReason::Finished => "finished",
            EndReason::LoadFailed => "loadFailed",
            EndReason::Stopped => "stopped",
            EndReason::Replaced => "replaced",
        }
    }
}

pub enum Event {
    TrackStart { track: TrackJson },
    TrackEnd { track: TrackJson, reason: EndReason },
    TrackException { track: TrackJson, exception: Failure },
    TrackStuck { track: TrackJson, threshold_ms: u64 },
    WebSocketClosed { code: u16, reason: String, by_remote: bool },
}

impl Event {
    /// Without `op`.
    fn json(&self, guild_id: u64) -> Value {
        let guild = guild_id.to_string();
        match self {
            Event::TrackStart { track } => json!({"type": "TrackStartEvent", "guildId": guild, "track": track}),
            Event::TrackEnd { track, reason } => {
                json!({"type": "TrackEndEvent", "guildId": guild, "track": track, "reason": reason.as_str()})
            }
            Event::TrackException { track, exception } => json!({
                "type": "TrackExceptionEvent", "guildId": guild, "track": track,
                "exception": ExceptionJson::from(exception),
            }),
            Event::TrackStuck { track, threshold_ms } => {
                json!({"type": "TrackStuckEvent", "guildId": guild, "track": track, "thresholdMs": threshold_ms})
            }
            Event::WebSocketClosed { code, reason, by_remote } => json!({
                "type": "WebSocketClosedEvent", "guildId": guild, "code": code, "reason": reason, "byRemote": by_remote,
            }),
        }
    }
}

pub struct Player {
    guild_id: u64,
    user_id: u64,
    sources: Arc<Sources>,
    out: Arc<Session>,
    me: Weak<Player>,
    /// songbird calls `take_frame` from its own thread, where `tokio::spawn` would panic.
    runtime: Handle,
    inner: Mutex<Inner>,
}

struct Inner {
    playing: Option<Playing>,
    /// Goes up with every track, so late results for an old one can be ignored.
    serial: u64,
    connected: bool,
    connection: Option<Voice>,
    voice: VoiceJson,
    /// Connecting or connected.
    voice_live: bool,
    volume: u16,
    paused: bool,
    /// As sent by the client, and parsed.
    filters: Value,
    applied: Arc<Filters>,
    gain: f32,
    limiter: Limiter,
    destroyed: bool,
    crossfade_ms: u64,
    /// Read by the encoder, on songbird's thread.
    bitrate: Arc<AtomicI32>,
    /// Started by us when the current track ends.
    next: Option<Queued>,
    /// Like `serial`, for the next track.
    next_serial: u64,
    /// The previous track, while it fades out.
    fading: Option<Fading>,
}

impl Inner {
    /// Voice gateway round trip in ms, once connected and measured.
    fn ping(&self) -> Option<i64> {
        let ping = self.connection.as_ref()?.ping.load(Relaxed);
        (self.connected && ping >= 0).then_some(ping)
    }
}

struct Queued {
    track: Track,
    user_data: Value,
    deck: Option<Deck>,
    stream: Option<Stream>,
    loading: bool,
}

struct Fading {
    /// `None` once it ran out. The fade still finishes.
    deck: Option<Deck>,
    /// In frames.
    done: u64,
    total: u64,
    swap: BassSwap,
}

impl Fading {
    fn of(old: Option<Playing>, total: u64) -> Option<Fading> {
        let deck = old.and_then(|old| old.deck)?;
        Some(Fading { deck: Some(deck), done: 0, total, swap: BassSwap::default() })
    }
}

struct Playing {
    track: TrackJson,
    info: TrackInfo,
    /// `None` until the stream is resolved.
    deck: Option<Deck>,
    /// Kept for the scan of the track's end.
    stream: Option<Stream>,
    /// Whether the scan has started, and where it found the sound to stop.
    scouted: bool,
    sound_ends_ms: Option<u64>,
    heard: bool,
    position_ms: u64,
    starved_ms: u64,
    /// We already asked for a second stream.
    retried: bool,
    /// 0 if unknown.
    length_ms: u64,
    /// `endTime` from the client.
    end_ms: Option<u64>,
    /// Only for the log.
    asked: std::time::Instant,
    resolve_ms: u64,
    kbps: Option<u64>,
    underrun_ms: u64,
    /// Set while a seek waits for audio.
    seeking: Option<std::time::Instant>,
}

impl Playing {
    fn new(track: TrackJson, info: TrackInfo, deck: Option<Deck>, length_ms: u64) -> Playing {
        Playing {
            track,
            info,
            deck,
            heard: false,
            position_ms: 0,
            stream: None,
            scouted: false,
            sound_ends_ms: None,
            starved_ms: 0,
            retried: false,
            length_ms,
            end_ms: None,
            asked: std::time::Instant::now(),
            resolve_ms: 0,
            kbps: None,
            underrun_ms: 0,
            seeking: None,
        }
    }

    /// The length or `endTime`, whichever comes first. 0 if unknown.
    fn ends_ms(&self) -> u64 {
        match self.end_ms {
            Some(end) if self.length_ms == 0 || end < self.length_ms => end,
            _ => self.length_ms,
        }
    }
}

impl Player {
    pub fn new(
        guild_id: u64,
        user_id: u64,
        sources: Arc<Sources>,
        out: Arc<Session>,
        update_interval: Duration,
    ) -> Arc<Player> {
        let inner = Inner {
            playing: None,
            serial: 0,
            connected: false,
            connection: None,
            voice: VoiceJson::default(),
            voice_live: false,
            volume: 100,
            paused: false,
            filters: json!({}),
            applied: Arc::default(),
            gain: 1.0,
            limiter: Limiter::default(),
            destroyed: false,
            crossfade_ms: 0,
            bitrate: Arc::new(AtomicI32::new(voice::BITRATE)),
            next: None,
            next_serial: 0,
            fading: None,
        };
        let player = Arc::new_cyclic(|me| Player {
            guild_id,
            user_id,
            sources,
            out,
            me: me.clone(),
            runtime: Handle::current(),
            inner: Mutex::new(inner),
        });
        let weak = Arc::downgrade(&player);
        tokio::spawn(async move {
            let mut ticks = interval_at(Instant::now() + update_interval, update_interval);
            loop {
                ticks.tick().await;
                if !weak.upgrade().is_some_and(|player| player.report()) {
                    break;
                }
            }
        });
        player
    }

    /// False once the player is destroyed.
    fn report(&self) -> bool {
        let inner = lock(&self.inner);
        if inner.playing.is_some() {
            self.out.send(Outgoing::PlayerUpdate { guild_id: self.guild_id, state: self.state(&inner) });
        }
        !inner.destroyed
    }

    fn state(&self, inner: &Inner) -> StateJson {
        StateJson {
            time: now_ms(),
            // songbird takes a frame exactly when it sends one, so this is what listeners are hearing
            // (there's a test for it in `voice`)
            position: inner.playing.as_ref().map_or(0, |playing| playing.position_ms),
            connected: inner.connected,
            ping: inner.ping().unwrap_or(-1),
        }
    }

    fn emit(&self, inner: &Inner, events: &[Event]) {
        for event in events {
            self.out.send(Outgoing::Event(event.json(self.guild_id)));
        }
        self.out.send(Outgoing::PlayerUpdate { guild_id: self.guild_id, state: self.state(inner) });
    }

    /// Announced right away like in Lavalink. Audio follows once voice and the stream are ready.
    pub fn play(&self, track: Track, user_data: Value, no_replace: bool) {
        let mut inner = lock(&self.inner);
        if inner.destroyed || (no_replace && inner.playing.is_some()) {
            return;
        }
        // with a crossfade, the old track keeps playing underneath
        let fade = inner.crossfade_ms / FRAME_MS;
        let old = self.end(&mut inner, EndReason::Replaced).filter(|old| old.heard && fade > 0);
        inner.fading = Fading::of(old, fade);
        self.forget_next(&mut inner);
        inner.serial += 1;
        let json = TrackJson::new(&track, user_data);
        inner.playing = Some(Playing::new(json.clone(), track.info.clone(), None, self.sources.length(&track.info)));
        tracing::info!(
            guild = self.guild_id,
            source = track.info.source_name,
            title = track.info.title,
            author = track.info.author,
            length = %clock(track.info.length),
            fade_ms = inner.fading.as_ref().map(|fading| fading.total * FRAME_MS),
            "track loaded"
        );
        self.emit(&inner, &[Event::TrackStart { track: json }]);
        self.resolve(inner.serial, track.info, false);
    }

    /// In ms, 0 turns it off.
    pub fn set_crossfade(&self, ms: u64) {
        lock(&self.inner).crossfade_ms = ms.min(MAX_CROSSFADE_MS);
    }

    pub fn set_bitrate(&self, bitrate: i32) {
        lock(&self.inner).bitrate.store(bitrate.clamp(voice::BITRATE, voice::MAX_BITRATE), Relaxed);
    }

    /// The track to start when the current one ends. We start it ourselves, so it's gapless or
    /// crossfaded.
    pub fn set_next(&self, next: Option<(Track, Value)>) {
        let mut inner = lock(&self.inner);
        if inner.destroyed {
            return;
        }
        self.forget_next(&mut inner);
        inner.next = next.map(|(track, user_data)| {
            // so that opening it later hits the cache
            self.sources.resolve_ahead(&track.info);
            Queued { track, user_data, deck: None, stream: None, loading: false }
        });
    }

    fn forget_next(&self, inner: &mut Inner) {
        inner.next = None;
        inner.next_serial += 1;
    }

    fn open_next(&self, serial: u64, info: TrackInfo) {
        let (me, sources) = (self.me.clone(), self.sources.clone());
        self.runtime.spawn(async move {
            let stream = sources.stream(&info).await;
            let Some(player) = me.upgrade() else { return };
            let mut inner = lock(&player.inner);
            if inner.next_serial != serial {
                return;
            }
            // if it failed, it'll fail again and be reported when the track starts
            if let (Some(next), Ok(stream)) = (inner.next.as_mut(), stream) {
                next.stream = Some(stream.clone());
                next.deck = Some(Deck::open(stream, BUFFER_FRAMES));
            }
        });
    }

    /// Scan the end of the track in the background to find where the sound stops. Otherwise a crossfade
    /// could end up fading silence.
    fn scout(&self, serial: u64, stream: Stream, length_ms: u64) {
        let (me, guild) = (self.me.clone(), self.guild_id);
        self.runtime.spawn(async move {
            let (started, from) = (std::time::Instant::now(), length_ms.saturating_sub(OUTRO_MS));
            let (mut deck, mut levels) = (Deck::open_at(stream, BUFFER_FRAMES, from), Vec::new());
            loop {
                match deck.read() {
                    DeckRead::Frame(frame) => levels.push(analysis::level(&frame)),
                    DeckRead::Finished => break,
                    DeckRead::Failed(_) => return,
                    DeckRead::Pending => tokio::time::sleep(Duration::from_millis(5)).await,
                }
                // give up on streams that stall or run past their length
                if started.elapsed() > Duration::from_millis(SCOUT_LEAD_MS) {
                    return;
                }
            }
            let Some(frames) = analysis::sound_ends(&levels) else { return };
            let ends = (from + frames as u64 * FRAME_MS).min(length_ms);
            let Some(player) = me.upgrade() else { return };
            let mut inner = lock(&player.inner);
            if inner.serial != serial {
                return;
            }
            if let Some(playing) = inner.playing.as_mut() {
                playing.sound_ends_ms = Some(ends);
                let (cut_ms, ms) = (length_ms - ends, started.elapsed().as_millis() as u64);
                tracing::info!(guild, sound_ends = %clock(ends), cut_ms, ms, "end of track measured");
            }
        });
    }

    /// Opens the next stream shortly before it's needed and starts the crossfade on time.
    fn look_ahead(&self, inner: &mut Inner) {
        let (crossfade_ms, serial, next_serial) = (inner.crossfade_ms, inner.serial, inner.next_serial);
        let (Some(playing), Some(next)) = (&mut inner.playing, &mut inner.next) else { return };
        let ends_ms = playing.ends_ms();
        if ends_ms == 0 {
            return;
        }
        // real time, not track time, in case there's a timescale
        let pace = inner.applied.pace();
        let until = |end_ms: u64| (end_ms.saturating_sub(playing.position_ms) as f64 / pace) as u64;
        let remaining = until(ends_ms);
        // an `endTime` decides where the fade ends, no matter what plays after it
        if crossfade_ms > 0
            && ends_ms == playing.length_ms
            && !playing.scouted
            && remaining <= crossfade_ms + OUTRO_MS + SCOUT_LEAD_MS
            && let Some(stream) = playing.stream.clone()
        {
            playing.scouted = true;
            self.scout(serial, stream, playing.length_ms);
        }
        let left = until(playing.sound_ends_ms.unwrap_or(ends_ms).min(ends_ms));
        if left <= crossfade_ms + PRELOAD_MS && !next.loading {
            next.loading = true;
            self.open_next(next_serial, next.track.info.clone());
        }
        // past its stated length, just let the track finish
        if crossfade_ms > 0 && remaining > 0 && left <= crossfade_ms && playing.heard && next.deck.is_some() {
            self.start_next(inner, left);
        }
    }

    /// Switch to the next track, fading the old one out over `fade_ms`. False if there isn't one.
    ///
    /// The last frame of a track is padded, so there can be up to 20 ms of silence between the two.
    fn start_next(&self, inner: &mut Inner, fade_ms: u64) -> bool {
        let Some(next) = inner.next.take() else { return false };
        inner.next_serial += 1;
        inner.serial += 1;
        let fade = fade_ms / FRAME_MS;
        // `replaced`, or the client would start a track of its own
        let old = self.end(inner, EndReason::Replaced).filter(|_| fade > 0);
        inner.fading = Fading::of(old, fade);
        let track = TrackJson::new(&next.track, next.user_data);
        let opened = next.deck.is_some();
        let length = self.sources.length(&next.track.info);
        let mut deck = next.deck;
        // skip the quiet intro when fading in
        if let Some(deck) = deck.as_mut().filter(|_| inner.crossfade_ms > 0) {
            deck.skip_quiet(INTRO_FRAMES);
        }
        let mut playing = Playing::new(track.clone(), next.track.info.clone(), deck, length);
        playing.stream = next.stream;
        inner.playing = Some(playing);
        tracing::info!(
            guild = self.guild_id,
            source = next.track.info.source_name,
            title = next.track.info.title,
            author = next.track.info.author,
            length = %clock(next.track.info.length),
            fade_ms,
            preloaded = opened,
            "next track started"
        );
        self.emit(inner, &[Event::TrackStart { track }]);
        if !opened {
            self.resolve(inner.serial, next.track.info, false);
        }
        true
    }

    /// Find the stream and open a deck on it.
    fn resolve(&self, serial: u64, info: TrackInfo, again: bool) {
        // hold the player weakly, so a slow source can't keep a destroyed one alive
        let (me, sources) = (self.me.clone(), self.sources.clone());
        self.runtime.spawn(async move {
            let started = std::time::Instant::now();
            let stream = match again {
                false => sources.stream(&info).await,
                true => sources.stream_again(&info).await,
            };
            let Some(player) = me.upgrade() else { return };
            let mut inner = lock(&player.inner);
            if inner.serial != serial {
                return;
            }
            let mixed_in = inner.crossfade_ms > 0 && inner.fading.is_some();
            let Some(playing) = inner.playing.as_mut() else { return };
            match stream {
                Ok(stream) => {
                    // a mirrored track is as long as its match
                    playing.length_ms = player.sources.length(&info);
                    playing.resolve_ms = started.elapsed().as_millis() as u64;
                    // bytes * 8 / ms = kbit/s
                    playing.kbps =
                        stream.length.filter(|_| playing.length_ms > 0).map(|bytes| bytes * 8 / playing.length_ms);
                    playing.stream = Some(stream.clone());
                    let mut deck = Deck::open_at(stream, BUFFER_FRAMES, playing.position_ms);
                    if mixed_in && playing.position_ms == 0 && playing.seeking.is_none() {
                        deck.skip_quiet(INTRO_FRAMES);
                    }
                    playing.deck = Some(deck);
                }
                Err(failure) => player.fail(&mut inner, failure),
            }
        });
    }

    /// Like lavaplayer, `loadFailed` if nothing was heard yet.
    fn fail(&self, inner: &mut Inner, exception: Failure) {
        let Some(old) = inner.playing.take() else { return };
        let reason = if old.heard { EndReason::Finished } else { EndReason::LoadFailed };
        tracing::warn!(
            guild = self.guild_id,
            track = old.info.identifier,
            message = exception.message,
            cause = exception.cause,
            "track failed"
        );
        let events = [
            Event::TrackException { track: old.track.clone(), exception },
            Event::TrackEnd { track: old.track, reason },
        ];
        self.emit(inner, &events);
    }

    pub fn stop(&self) {
        let mut inner = lock(&self.inner);
        self.forget_next(&mut inner);
        self.end(&mut inner, EndReason::Stopped);
        inner.fading = None;
    }

    fn end(&self, inner: &mut Inner, reason: EndReason) -> Option<Playing> {
        let old = inner.playing.take()?;
        let stats = old.deck.as_ref().map(|deck| &deck.stats);
        // how much faster than real time we decoded
        let speed = stats.map(|stats| (stats.frames.load(Relaxed) * FRAME_MS * 1000, stats.busy_us.load(Relaxed)));
        tracing::info!(
            guild = self.guild_id,
            reason = reason.as_str(),
            played = %clock(old.position_ms),
            of = %clock(old.length_ms),
            underrun_ms = old.underrun_ms,
            decode_speed = speed.filter(|(_, busy)| *busy > 0).map(|(audio, busy)| format!("{}x", audio / busy)),
            title = old.info.title,
            "track ended"
        );
        self.emit(inner, &[Event::TrackEnd { track: old.track.clone(), reason }]);
        Some(old)
    }

    fn log_started(&self, playing: &Playing, ping_ms: Option<i64>) {
        let opened = playing.deck.as_ref().and_then(|deck| deck.stats.opened.get());
        tracing::info!(
            guild = self.guild_id,
            start_ms = playing.asked.elapsed().as_millis() as u64,
            resolve_ms = playing.resolve_ms,
            open_ms = opened.map(|opened| opened.open_ms),
            codec = opened.map(|opened| opened.codec.as_str()),
            hz = opened.map(|opened| opened.sample_rate),
            channels = playing.deck.as_ref().map(|deck| deck.stats.channels.load(Relaxed)),
            kbps = playing.kbps,
            ping_ms,
            source = playing.info.source_name,
            "audio started"
        );
    }

    pub fn destroy(&self) {
        let mut inner = lock(&self.inner);
        inner.destroyed = true;
        inner.connected = false;
        inner.voice_live = false;
        // dropping the driver leaves the channel
        inner.connection = None;
        self.forget_next(&mut inner);
        self.end(&mut inner, EndReason::Stopped);
    }

    /// Reopens the stream at `position`. Past the end, the track is over.
    pub fn seek(&self, position: u64) {
        let mut inner = lock(&self.inner);
        let serial = inner.serial;
        let Some(playing) = inner.playing.as_mut().filter(|playing| playing.info.is_seekable) else { return };
        if playing.ends_ms() > 0 && position >= playing.ends_ms() {
            if !self.start_next(&mut inner, 0) {
                self.end(&mut inner, EndReason::Finished);
            }
            return;
        }
        playing.position_ms = position;
        playing.starved_ms = 0;
        playing.seeking = playing.heard.then(std::time::Instant::now);
        // without a deck the stream is still resolving and will open at the new position anyway
        let (old, heard, info) = (playing.deck.take(), playing.heard, playing.info.clone());
        let reopen = old.is_some();
        // the old position keeps playing until the new one has audio
        inner.fading = old.filter(|_| heard && !inner.paused).map(|old| Fading {
            deck: Some(old),
            done: 0,
            total: SEEK_FADE_FRAMES,
            swap: BassSwap::default(),
        });
        if reopen {
            self.resolve(serial, info, false);
        }
        self.out.send(Outgoing::PlayerUpdate { guild_id: self.guild_id, state: self.state(&inner) });
    }

    /// `None` goes back to the track's length.
    pub fn set_end(&self, end: Option<u64>) {
        if let Some(playing) = lock(&self.inner).playing.as_mut() {
            playing.end_ms = end;
        }
    }

    pub fn track(&self) -> Option<TrackInfo> {
        lock(&self.inner).playing.as_ref().map(|playing| playing.info.clone())
    }

    /// Applies from the next frame. Filters are already validated here.
    pub fn update(&self, volume: Option<u16>, paused: Option<bool>, filters: Option<Value>) {
        let mut inner = lock(&self.inner);
        inner.volume = volume.unwrap_or(inner.volume);
        inner.paused = paused.unwrap_or(inner.paused);
        if let Some(filters) = filters {
            inner.applied = Arc::new(Filters::parse(&filters).unwrap_or_default());
            inner.filters = filters;
        }
    }

    /// False if we're already using this connection.
    pub fn set_voice(&self, voice: VoiceJson) -> bool {
        let mut inner = lock(&self.inner);
        if inner.destroyed || (inner.voice_live && inner.voice == voice) {
            return false;
        }
        let was_live = std::mem::replace(&mut inner.voice_live, true);
        inner.connected = false;
        inner.voice = voice.clone();
        let (user_id, guild_id, me) = (self.user_id, self.guild_id, self.me.clone());
        let bitrate = inner.bitrate.clone();
        let connection = inner.connection.get_or_insert_with(|| Voice::new(user_id, guild_id, me, bitrate));
        if was_live {
            connection.leave();
        }
        let connecting = connection.connect(&voice);
        drop(inner);
        self.runtime.spawn(async move {
            // the client hears about it as a WebSocketClosedEvent, see `voice_closed`
            if let Err(failure) = connecting.await {
                tracing::warn!(
                    guild = guild_id,
                    message = failure.message,
                    cause = failure.cause,
                    "voice not connected"
                );
            }
        });
        true
    }

    pub fn set_connected(&self, connected: bool) {
        let was = std::mem::replace(&mut lock(&self.inner).connected, connected);
        if connected && !was {
            tracing::info!(guild = self.guild_id, "voice connected");
        }
    }

    /// Voice was lost, and not because we left.
    pub fn voice_closed(&self, code: u16, reason: String, by_remote: bool) {
        let mut inner = lock(&self.inner);
        inner.connected = false;
        inner.voice_live = false;
        tracing::info!(guild = self.guild_id, code, reason, by_remote, "voice closed");
        self.emit(&inner, &[Event::WebSocketClosed { code, reason, by_remote }]);
    }

    pub fn ping(&self) -> Option<i64> {
        lock(&self.inner).ping()
    }

    pub fn is_playing(&self) -> bool {
        lock(&self.inner).playing.is_some()
    }

    pub fn snapshot(&self) -> PlayerJson {
        let inner = lock(&self.inner);
        PlayerJson {
            guild_id: self.guild_id.to_string(),
            track: inner.playing.as_ref().map(|playing| playing.track.clone()),
            volume: inner.volume,
            paused: inner.paused,
            state: self.state(&inner),
            voice: inner.voice.clone(),
            filters: inner.filters.clone(),
            crossfade_ms: inner.crossfade_ms,
            bitrate: inner.bitrate.load(Relaxed),
            next_track: inner.next.as_ref().map(|next| TrackJson::new(&next.track, next.user_data.clone())),
        }
    }

    /// The next 20 ms, or silence if there's nothing to play. Never blocks.
    #[cfg(test)]
    pub fn take_frame(&self) -> Frame {
        self.take_sound().0
    }

    /// Like `take_frame`, plus the original Opus packet when nothing changed the audio. Encoding is
    /// most of what a player costs, so skipping it matters.
    pub fn take_sound(&self) -> Sound {
        let silence = || (SILENCE, Some(OPUS_SILENCE.to_vec()));
        let mut inner = lock(&self.inner);
        if !inner.connected || inner.paused {
            return silence();
        }
        let new = self.advance(&mut inner);
        let (mut frame, packet) = new.clone().unwrap_or_else(silence);
        let new = new.map(|(frame, _)| frame);
        // don't let the old track outlive a stop or a failure
        if inner.playing.is_none() {
            inner.fading = None;
        }
        let mixed = inner.fading.is_some();
        let filters = inner.applied.clone();
        if let Some(fading) = inner.fading.as_mut() {
            let old = match fading.deck.as_mut().map(|deck| filtered(deck, &filters)) {
                Some(DeckRead::Frame(old)) => Some(old),
                // nothing decoded yet, that's not the end
                Some(DeckRead::Pending) => None,
                _ => {
                    fading.deck = None;
                    None
                }
            };
            // the fade waits until the new track has audio
            let moved = fading.done + u64::from(new.is_some());
            crossfade(
                &mut frame,
                old.as_ref(),
                fading.done as f32 / fading.total as f32,
                moved as f32 / fading.total as f32,
                &mut fading.swap,
            );
            fading.done = moved;
            if fading.done >= fading.total {
                inner.fading = None;
            }
        }
        let gain = volume_gain(inner.volume);
        let before = std::mem::replace(&mut inner.gain, gain);
        let loud = gain == 1.0 && before == 1.0;
        let packet = packet.filter(|_| !mixed && (loud || new.is_none()));
        if packet.is_none() {
            if !loud {
                ramp(&mut frame, before, gain);
            }
            inner.limiter.run(&mut frame);
        }
        (frame, packet)
    }

    fn advance(&self, inner: &mut Inner) -> Option<Sound> {
        self.look_ahead(inner);
        let filters = inner.applied.clone();
        let ping = inner.ping();
        // a second round if the next track just took over
        for _ in 0..2 {
            let serial = inner.serial;
            let playing = inner.playing.as_mut()?;
            if playing.end_ms.is_some_and(|end| playing.position_ms >= end) {
                if !self.start_next(inner, 0) {
                    self.end(inner, EndReason::Finished);
                    return None;
                }
                continue;
            }
            match playing.deck.as_mut().map_or(DeckRead::Pending, |deck| filtered(deck, &filters)) {
                DeckRead::Frame(frame) => {
                    if !playing.heard {
                        self.log_started(playing, ping);
                    }
                    if let Some(asked) = playing.seeking.take() {
                        let (to, ms) = (clock(playing.position_ms), asked.elapsed().as_millis() as u64);
                        tracing::info!(guild = self.guild_id, to = %to, ms, "seeked");
                    }
                    let skipped_ms = playing.deck.as_mut().map_or(0, Deck::take_skipped) * FRAME_MS;
                    if skipped_ms > 0 {
                        tracing::info!(guild = self.guild_id, ms = skipped_ms, "quiet start skipped");
                    }
                    playing.starved_ms = 0;
                    playing.position_ms += playing.deck.as_mut().map_or(0, Deck::take_moved) * FRAME_MS;
                    playing.heard = true;
                    count_frame(true);
                    return Some((frame, playing.deck.as_mut().and_then(Deck::take_packet)));
                }
                DeckRead::Pending => {
                    // an audible gap
                    if playing.deck.is_some() && playing.seeking.is_none() {
                        count_frame(false);
                        playing.underrun_ms += if playing.heard { FRAME_MS } else { 0 };
                    }
                    playing.starved_ms += FRAME_MS;
                    if playing.starved_ms == STUCK_MS {
                        let track = playing.track.clone();
                        self.emit(inner, &[Event::TrackStuck { track, threshold_ms: STUCK_MS }]);
                    }
                    return None;
                }
                DeckRead::Finished => {
                    if !self.start_next(inner, 0) {
                        self.end(inner, EndReason::Finished);
                        return None;
                    }
                }
                // The URL may just have gone stale, so ask once more. A stream that breaks after it was
                // heard ends the track.
                DeckRead::Failed(_) if !playing.heard && !playing.retried => {
                    playing.retried = true;
                    playing.deck = None;
                    let info = playing.info.clone();
                    self.resolve(serial, info, true);
                    return None;
                }
                DeckRead::Failed(failure) => {
                    self.fail(inner, failure);
                    return None;
                }
            }
        }
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        audio::deck::tests::serve,
        session::Sessions,
        source::{
            BoxFuture, LoadResult, Severity, Source, Stream,
            tests::{info, stream},
        },
        track::{self, TrackInfo},
    };
    use serde_json::json;
    use std::time::Instant;

    type Resolved = Result<Stream, Failure>;

    /// `first` answers `stream` (never, if `None`), `again` answers `stream_again`. With `files` set,
    /// identifiers are fixture names.
    pub struct Fake {
        first: Option<Resolved>,
        again: Resolved,
        files: Option<String>,
    }

    impl Source for Fake {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn load<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Option<LoadResult>> {
            Box::pin(async { None })
        }
        fn stream<'a>(&'a self, info: &'a TrackInfo) -> BoxFuture<'a, Resolved> {
            Box::pin(async {
                if let Some(base) = &self.files {
                    return Ok(stream(&format!("{base}/full/{}", info.identifier)));
                }
                match &self.first {
                    Some(first) => first.clone(),
                    None => std::future::pending().await,
                }
            })
        }
        fn stream_again<'a>(&'a self, _: &'a TrackInfo) -> BoxFuture<'a, Resolved> {
            Box::pin(async { self.again.clone() })
        }
    }

    struct Stand {
        player: Arc<Player>,
        session: Arc<Session>,
        socket: u64,
    }

    /// A connected player for guild 7.
    async fn stand_every(every: Duration, source: impl FnOnce(&str) -> Fake) -> Stand {
        let (base, _) = serve().await;
        let session = Sessions::new().create(1);
        let socket = session.attach();
        let sources = Arc::new(Sources::new(vec![Arc::new(source(&base))]));
        let player = Player::new(7, 1, sources, session.clone(), every);
        player.set_connected(true);
        Stand { player, session, socket }
    }

    async fn stand(source: impl FnOnce(&str) -> Fake) -> Stand {
        stand_every(Duration::from_secs(3600), source).await
    }

    fn tone(base: &str) -> Resolved {
        Ok(stream(&format!("{base}/full/tone.webm")))
    }

    fn missing(base: &str) -> Resolved {
        Ok(stream(&format!("{base}/full/missing.webm")))
    }

    fn plays(base: &str) -> Fake {
        Fake { first: Some(tone(base)), again: tone(base), files: None }
    }

    fn files(base: &str) -> Fake {
        Fake { first: None, again: tone(base), files: Some(base.to_string()) }
    }

    fn file_track(name: &str, length: u64) -> Track {
        let mut track = a_track();
        (track.info.identifier, track.info.length) = (name.to_string(), length);
        track
    }

    pub fn never(base: &str) -> Fake {
        Fake { first: None, again: tone(base), files: None }
    }

    pub fn a_track() -> Track {
        Track { info: info("fake"), details: vec![] }
    }

    fn silent(frame: &Frame) -> bool {
        frame.iter().all(|sample| *sample == 0.0)
    }

    impl Stand {
        /// Take frames like the sender would. Returns the ones with audio.
        async fn pump(&self, done: impl Fn(&Player) -> bool) -> Vec<Frame> {
            let (mut frames, started) = (Vec::new(), Instant::now());
            while !done(&self.player) {
                assert!(started.elapsed() < Duration::from_secs(10), "not done after {} frames", frames.len());
                let frame = self.player.take_frame();
                if silent(&frame) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } else {
                    frames.push(frame);
                }
            }
            frames
        }

        async fn to_the_end(&self) -> Vec<Frame> {
            self.pump(|player| player.snapshot().track.is_none()).await
        }

        async fn past(&self, position: u64) {
            self.pump(|player| player.snapshot().state.position >= position).await;
        }

        async fn messages(&self) -> Vec<Outgoing> {
            let mut messages = Vec::new();
            while self.session.queued() > 0 {
                messages.extend(self.session.recv(self.socket).await);
            }
            messages
        }

        async fn events(&self) -> Vec<Value> {
            let events = self.messages().await.into_iter().filter_map(|message| match message {
                Outgoing::Event(event) => Some(event),
                _ => None,
            });
            events.collect()
        }
    }

    fn kinds(events: &[Value]) -> Vec<(&str, Option<&str>)> {
        events.iter().map(|e| (e["type"].as_str().unwrap(), e["reason"].as_str())).collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_starts_and_finishes_with_its_user_data() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!({"requester": 5}), false);
        let frames = stand.to_the_end().await;
        assert!((97..=103).contains(&frames.len()), "{} frames", frames.len());

        let events = stand.events().await;
        assert_eq!(kinds(&events), [("TrackStartEvent", None), ("TrackEndEvent", Some("finished"))]);
        for event in &events {
            assert_eq!(event["guildId"], "7");
            assert_eq!(event["track"]["encoded"], track::encode(&a_track()));
            assert_eq!(event["track"]["info"]["title"], "title");
            assert_eq!(event["track"]["userData"], json!({"requester": 5}));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_sent_before_voice_waits_at_position_zero() {
        let stand = stand(plays).await;
        stand.player.set_connected(false);
        stand.player.play(a_track(), json!({}), false);
        // let the deck fill up
        tokio::time::sleep(Duration::from_millis(300)).await;
        for _ in 0..50 {
            assert!(silent(&stand.player.take_frame()));
        }
        assert_eq!(stand.player.snapshot().state.position, 0);
        assert!(!stand.player.snapshot().state.connected);
        // announced with or without voice, like Lavalink
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None)]);

        stand.player.set_connected(true);
        let frames = stand.pump(|player| player.snapshot().state.position >= 200).await;
        assert_eq!(frames.len(), 10);
        assert_eq!(stand.events().await, Vec::<Value>::new());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn position_counts_20_ms_for_each_frame_taken() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!({}), false);
        stand.past(1000).await;
        // 50 frames, no matter how often nothing was ready
        assert_eq!(stand.player.snapshot().state.position, 1000);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_track_replaces_the_first() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!(1), false);
        stand.past(100).await;
        stand.player.play(a_track(), json!(2), false);
        assert_eq!(stand.player.snapshot().state.position, 0);

        let events = stand.events().await;
        let expected = [("TrackStartEvent", None), ("TrackEndEvent", Some("replaced")), ("TrackStartEvent", None)];
        assert_eq!(kinds(&events), expected);
        stand.past(100).await;
        assert_eq!(stand.events().await, Vec::<Value>::new());
        let user_data: Vec<&Value> = events.iter().map(|event| &event["track"]["userData"]).collect();
        assert_eq!(user_data, [&json!(1), &json!(1), &json!(2)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_replace_leaves_the_loaded_track_alone() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!(1), false);
        stand.past(100).await;
        stand.player.play(a_track(), json!(2), true);
        stand.to_the_end().await;

        let events = stand.events().await;
        assert_eq!(kinds(&events), [("TrackStartEvent", None), ("TrackEndEvent", Some("finished"))]);
        assert_eq!(events[1]["track"]["userData"], json!(1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_replace_with_nothing_loaded_plays() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!(1), true);
        stand.past(100).await;
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_source_that_fails_gives_an_exception_then_load_failed() {
        let private = Failure::new(Severity::Common, "This video is private", "LOGIN_REQUIRED");
        // the source already said no, don't ask again
        let stand = stand(|base| Fake { first: Some(Err(private)), again: tone(base), files: None }).await;
        stand.player.play(a_track(), json!("mine"), false);
        stand.to_the_end().await;

        let events = stand.events().await;
        let expected =
            [("TrackStartEvent", None), ("TrackExceptionEvent", None), ("TrackEndEvent", Some("loadFailed"))];
        assert_eq!(kinds(&events), expected);
        let exception = json!({
            "message": "This video is private", "severity": "common",
            "cause": "LOGIN_REQUIRED", "causeStackTrace": "LOGIN_REQUIRED",
        });
        assert_eq!(events[1]["exception"], exception);
        assert_eq!(events[1]["guildId"], "7");
        assert_eq!(events[1]["track"]["userData"], "mine");
        assert_eq!(events[2]["track"]["userData"], "mine");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_refused_when_opened_is_resolved_once_more() {
        let stand = stand(|base| Fake { first: Some(missing(base)), again: tone(base), files: None }).await;
        stand.player.play(a_track(), json!({}), false);
        let frames = stand.to_the_end().await;
        assert!((97..=103).contains(&frames.len()), "{} frames", frames.len());
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None), ("TrackEndEvent", Some("finished"))]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_refused_twice_gives_an_exception_then_load_failed() {
        let stand = stand(|base| Fake { first: Some(missing(base)), again: missing(base), files: None }).await;
        stand.player.play(a_track(), json!({}), false);
        stand.to_the_end().await;

        let events = stand.events().await;
        let expected =
            [("TrackStartEvent", None), ("TrackExceptionEvent", None), ("TrackEndEvent", Some("loadFailed"))];
        assert_eq!(kinds(&events), expected);
        assert_eq!(events[1]["exception"]["message"], "The stream could not be opened");
        assert_eq!(events[1]["exception"]["severity"], "suspicious");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failure_after_the_track_started_ends_it_as_finished() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!({}), false);
        stand.past(100).await;
        // no fixture breaks halfway, so fake it
        let broken = Failure::new(Severity::Fault, "The stream broke", "connection reset");
        stand.player.fail(&mut lock(&stand.player.inner), broken);

        let events = stand.events().await;
        let expected = [("TrackStartEvent", None), ("TrackExceptionEvent", None), ("TrackEndEvent", Some("finished"))];
        assert_eq!(kinds(&events), expected);
        assert_eq!(events[1]["exception"]["severity"], "fault");
        assert_eq!(stand.player.snapshot().track, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_ends_the_track_as_stopped() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!({}), false);
        stand.past(100).await;
        stand.player.stop();

        assert_eq!(stand.player.snapshot().track, None);
        assert_eq!(stand.player.snapshot().state.position, 0);
        assert!(silent(&stand.player.take_frame()));
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None), ("TrackEndEvent", Some("stopped"))]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_with_nothing_loaded_says_nothing() {
        let stand = stand(plays).await;
        stand.player.stop();
        assert_eq!(stand.messages().await.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_resolved_after_its_track_was_stopped_is_dropped() {
        let stand = stand(|base| Fake { first: Some(missing(base)), again: tone(base), files: None }).await;
        stand.player.play(a_track(), json!({}), false);
        stand.player.stop();
        tokio::time::sleep(Duration::from_millis(200)).await;
        for _ in 0..20 {
            assert!(silent(&stand.player.take_frame()));
        }
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None), ("TrackEndEvent", Some("stopped"))]);
    }

    /// `stopped`, like Lavalink 4.2.2.
    #[tokio::test(flavor = "multi_thread")]
    async fn destroy_while_playing_ends_the_track_as_stopped() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!({}), false);
        stand.past(100).await;
        stand.player.destroy();
        stand.player.destroy();
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None), ("TrackEndEvent", Some("stopped"))]);

        stand.player.play(a_track(), json!({}), false);
        assert_eq!(stand.player.snapshot().track, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_that_gives_no_audio_for_10_s_is_stuck_once() {
        let stand = stand(never).await;
        stand.player.play(a_track(), json!("mine"), false);
        // 10 s without audio
        for _ in 0..499 {
            assert!(silent(&stand.player.take_frame()));
        }
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None)]);
        for _ in 0..600 {
            stand.player.take_frame();
        }
        let events = stand.events().await;
        assert_eq!(kinds(&events), [("TrackStuckEvent", None)]);
        assert_eq!(events[0]["thresholdMs"], 10_000);
        assert_eq!(events[0]["track"]["userData"], "mine");
        // what to do about it is up to the client
        assert!(stand.player.snapshot().track.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_for_voice_is_not_stuck() {
        let stand = stand(never).await;
        stand.player.set_connected(false);
        stand.player.play(a_track(), json!({}), false);
        for _ in 0..600 {
            stand.player.take_frame();
        }
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_event_is_followed_by_a_player_update() {
        let stand = stand(plays).await;
        stand.player.play(a_track(), json!({}), false);
        stand.to_the_end().await;

        let frames: Vec<Value> = stand.messages().await.iter().map(Outgoing::frame).collect();
        let ops: Vec<&str> = frames.iter().map(|frame| frame["op"].as_str().unwrap()).collect();
        assert_eq!(ops, ["event", "playerUpdate", "event", "playerUpdate"]);
        assert_eq!(frames[1]["guildId"], "7");
        assert_eq!(frames[1]["state"]["connected"], true);
        assert_eq!(frames[1]["state"]["position"], 0);
        assert_eq!(frames[3]["state"]["position"], 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn player_updates_go_out_at_the_interval_while_a_track_is_loaded() {
        let stand = stand_every(Duration::from_millis(20), never).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(stand.messages().await.len(), 0);

        stand.player.play(a_track(), json!({}), false);
        stand.messages().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let updates = stand.messages().await;
        assert!(updates.len() >= 3, "{} updates", updates.len());
        assert!(updates.iter().all(|message| matches!(message, Outgoing::PlayerUpdate { guild_id: 7, .. })));

        stand.player.stop();
        stand.messages().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(stand.messages().await.len(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_played_faster_is_over_sooner_and_its_position_keeps_up() {
        let stand = stand(plays).await;
        stand.player.update(None, None, Some(json!({"timescale": {"speed": 2.0}})));
        stand.player.play(a_track(), json!({}), false);
        let (mut heard, started) = (0, Instant::now());
        let mut last = 0;
        while stand.player.is_playing() {
            heard += usize::from(stand.player.take_frame().iter().any(|sample| *sample != 0.0));
            last = stand.player.snapshot().state.position.max(last);
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(started.elapsed() < Duration::from_secs(10), "stalled");
        }
        assert!((48..=53).contains(&heard), "{heard} frames of a track of 100");
        assert!((1980..=2040).contains(&last), "{last} ms");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_snapshot_is_lavalinks_player_object() {
        let stand = stand(plays).await;
        stand.player.update(Some(80), None, Some(json!({"timescale": {"speed": 1.1}})));
        stand.player.play(a_track(), json!({"requester": 5}), false);
        stand.past(100).await;
        stand.player.update(None, Some(true), None);
        stand.player.update(None, None, None);

        let player = serde_json::to_value(stand.player.snapshot()).unwrap();
        assert_eq!(player["guildId"], "7");
        assert_eq!(player["track"]["encoded"], track::encode(&a_track()));
        assert_eq!(player["track"]["userData"], json!({"requester": 5}));
        assert_eq!(player["volume"], 80);
        assert_eq!(player["paused"], true);
        assert_eq!(player["filters"], json!({"timescale": {"speed": 1.1}}));
        assert_eq!(player["state"]["position"], 100);
        assert_eq!(player["state"]["connected"], true);
        assert_eq!(player["voice"], json!({"token": "", "endpoint": "", "sessionId": "", "channelId": null}));
        // ours
        assert_eq!((&player["crossfadeMs"], &player["nextTrack"]), (&json!(0), &Value::Null));
    }

    fn tone_track() -> Track {
        let mut track = a_track();
        track.info.length = 2000;
        track
    }

    fn peak(frame: &Frame) -> f32 {
        frame.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()))
    }

    impl Stand {
        /// The peak of every frame, from the first with audio to the last.
        async fn peaks(&self) -> Vec<f32> {
            let (mut peaks, started) = (Vec::new(), Instant::now());
            while self.player.snapshot().track.is_some() {
                assert!(started.elapsed() < Duration::from_secs(10), "not done after {} frames", peaks.len());
                let peak = peak(&self.player.take_frame());
                if !peaks.is_empty() || peak > 0.0 {
                    peaks.push(peak);
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            while peaks.last() == Some(&0.0) {
                peaks.pop();
            }
            peaks
        }

        /// For every frame, whether it went out as its original packet.
        async fn untouched(&self) -> Vec<bool> {
            let (mut untouched, started) = (Vec::new(), Instant::now());
            while self.player.snapshot().track.is_some() {
                assert!(started.elapsed() < Duration::from_secs(10), "not done after {} frames", untouched.len());
                let (frame, packet) = self.player.take_sound();
                if !untouched.is_empty() || peak(&frame) > 0.0 {
                    untouched.push(packet.is_some_and(|packet| packet != OPUS_SILENCE));
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            untouched
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_leaves_no_gap_the_old_sound_plays_until_the_new_is_there() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        let started = Instant::now();
        stand.past(200).await;
        // the test reads much faster than real time, let the decoder get ahead
        tokio::time::sleep(Duration::from_millis(200)).await;
        stand.player.seek(1000);
        let mut frames = 0;
        while stand.player.snapshot().track.is_some() {
            assert!(started.elapsed() < Duration::from_secs(10), "not done after {frames} frames");
            let (frame, _) = stand.player.take_sound();
            if stand.player.snapshot().track.is_some() {
                assert!(peak(&frame) > 0.01, "silence {frames} frames after the seek");
                frames += 1;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // the second half, plus what the old position played in the meantime
        assert!((45..=140).contains(&frames), "{frames} frames");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_nothing_is_done_to_goes_out_as_the_packets_it_came_in() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        let untouched = stand.untouched().await;
        let sent = untouched.iter().filter(|untouched| **untouched).count();
        assert!(untouched.len() >= 95 && sent >= untouched.len() - 2, "{sent} of {}", untouched.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_at_another_volume_is_encoded_again() {
        let stand = stand(plays).await;
        stand.player.update(Some(80), None, None);
        stand.player.play(tone_track(), json!(1), false);
        let untouched = stand.untouched().await;
        assert!(untouched.len() >= 95 && untouched.iter().all(|untouched| !untouched));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_the_frames_of_a_crossfade_are_encoded_again() {
        let stand = stand(plays).await;
        stand.player.set_crossfade(1000);
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_next(Some((tone_track(), json!(2))));
        let untouched = stand.untouched().await;
        // two tracks of 2 s with 1 s shared
        let mixed = untouched.iter().filter(|untouched| !**untouched).count();
        assert!((45..=58).contains(&mixed), "{mixed} of {} mixed", untouched.len());
        assert!(untouched[10] && untouched[untouched.len() - 10], "the tracks' own parts were touched");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn silence_is_sent_as_the_packet_opus_has_for_it() {
        let stand = stand(plays).await;
        assert_eq!(stand.player.take_sound().1.as_deref(), Some(&OPUS_SILENCE[..]));
        stand.player.update(None, Some(true), None);
        stand.player.play(tone_track(), json!(1), false);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(stand.player.take_sound().1.as_deref(), Some(&OPUS_SILENCE[..]), "paused");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_moves_the_position_and_plays_on_from_there() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.past(200).await;
        stand.messages().await;
        stand.player.seek(1500);
        assert_eq!(stand.player.snapshot().state.position, 1500);
        // right away, not with the next update
        let told = stand.messages().await;
        assert!(matches!(told[..], [Outgoing::PlayerUpdate { ref state, .. }] if state.position == 1500));

        // the last half second, plus what the old position played in the meantime
        let frames = stand.to_the_end().await;
        assert!((22..=120).contains(&frames.len()), "{} frames", frames.len());
        assert_eq!(kinds(&stand.events().await), [("TrackEndEvent", Some("finished"))]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_before_the_audio_started_is_where_it_starts() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.player.seek(1000);
        let frames = stand.to_the_end().await;
        assert!((47..=53).contains(&frames.len()), "{} frames", frames.len());
        let expected = [("TrackStartEvent", None), ("TrackEndEvent", Some("finished"))];
        assert_eq!(kinds(&stand.events().await), expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_past_the_end_finishes_the_track_and_starts_the_next() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.past(200).await;
        stand.player.seek(5000);
        assert!(stand.player.snapshot().track.is_none());

        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_next(Some((tone_track(), json!(2))));
        stand.past(200).await;
        stand.player.seek(5000);
        assert_eq!(serde_json::to_value(stand.player.snapshot()).unwrap()["track"]["userData"], 2);
        assert_eq!(stand.player.snapshot().state.position, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_track_ends_where_the_client_asked_and_the_next_one_starts_there() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_end(Some(500));
        assert_eq!(stand.to_the_end().await.len(), 25);
        let expected = [("TrackStartEvent", None), ("TrackEndEvent", Some("finished"))];
        assert_eq!(kinds(&stand.events().await), expected);

        // a new track doesn't inherit the end, and `None` resets it
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_end(Some(500));
        stand.player.set_end(None);
        assert!(stand.to_the_end().await.len() > 90);

        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_end(Some(500));
        stand.player.set_next(Some((tone_track(), json!(2))));
        let frames = stand.pump(|p| p.snapshot().track.is_some_and(|track| track.user_data == json!(2))).await;
        assert!((25..=26).contains(&frames.len()), "{} frames", frames.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seek_on_a_track_that_cannot_seek_is_ignored() {
        let stand = stand(plays).await;
        let mut live = tone_track();
        live.info.is_seekable = false;
        stand.player.play(live, json!(1), false);
        stand.past(200).await;
        stand.player.seek(1500);
        assert!(stand.player.snapshot().state.position < 400);
        stand.player.seek(0);
        assert!(stand.to_the_end().await.len() < 95);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_next_track_follows_without_a_gap_and_is_announced() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_next(Some((tone_track(), json!(2))));
        assert_eq!(serde_json::to_value(stand.player.snapshot()).unwrap()["nextTrack"]["userData"], 2);

        let peaks = stand.peaks().await;
        assert!((194..=206).contains(&peaks.len()), "{} frames", peaks.len());
        assert_eq!(peaks.iter().position(|peak| *peak == 0.0), None, "a silent frame between the tracks");

        // `replaced`, or the client would start a track of its own
        let events = stand.events().await;
        let expected = [
            ("TrackStartEvent", None),
            ("TrackEndEvent", Some("replaced")),
            ("TrackStartEvent", None),
            ("TrackEndEvent", Some("finished")),
        ];
        assert_eq!(kinds(&events), expected);
        let user_data: Vec<&Value> = events.iter().map(|event| &event["track"]["userData"]).collect();
        assert_eq!(user_data, [&json!(1), &json!(1), &json!(2), &json!(2)]);
        assert_eq!(serde_json::to_value(stand.player.snapshot()).unwrap()["nextTrack"], Value::Null);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_a_crossfade_the_next_track_starts_that_long_before_the_end() {
        let stand = stand(plays).await;
        stand.player.set_crossfade(1000);
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_next(Some((tone_track(), json!(2))));

        // two tracks of 2 s with 1 s shared
        let peaks = stand.peaks().await;
        assert!((144..=156).contains(&peaks.len()), "{} frames", peaks.len());
        assert_eq!(peaks.iter().position(|peak| *peak == 0.0), None, "a silent frame");
        let expected = [
            ("TrackStartEvent", None),
            ("TrackEndEvent", Some("replaced")),
            ("TrackStartEvent", None),
            ("TrackEndEvent", Some("finished")),
        ];
        assert_eq!(kinds(&stand.events().await), expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_a_crossfade_the_next_track_comes_in_at_its_first_sound() {
        let stand = stand(files).await;
        stand.player.set_crossfade(1000);
        stand.player.play(file_track("tone.webm", 2000), json!(1), false);
        // 1.5 s of silence, then 2 s of tone
        stand.player.set_next(Some((file_track("tone-late.webm", 3500), json!(2))));
        // the silence is skipped
        let peaks = stand.peaks().await;
        assert!((144..=160).contains(&peaks.len()), "{} frames", peaks.len());
        assert_eq!(
            kinds(&stand.events().await)[1..3],
            [("TrackEndEvent", Some("replaced")), ("TrackStartEvent", None)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn with_a_crossfade_the_fade_starts_where_the_sound_ends() {
        let stand = stand(files).await;
        stand.player.set_crossfade(1000);
        // 4 s of tone, then 3 s of silence
        stand.player.play(file_track("tone-then-quiet.webm", 7000), json!(1), false);
        stand.player.set_next(Some((file_track("tone.webm", 2000), json!(2))));
        // the silence is cut
        let peaks = stand.peaks().await;
        assert!((240..=262).contains(&peaks.len()), "{} frames", peaks.len());
        assert_eq!(peaks.iter().position(|peak| *peak < 0.01), None, "a silent frame");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_crossfade_silence_is_played_as_it_was_recorded() {
        let stand = stand(files).await;
        stand.player.play(file_track("tone.webm", 2000), json!(1), false);
        stand.player.set_next(Some((file_track("tone-late.webm", 3500), json!(2))));
        let peaks = stand.peaks().await;
        assert!((268..=282).contains(&peaks.len()), "{} frames", peaks.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_skip_with_a_crossfade_keeps_the_old_track_sounding_under_the_new_one() {
        let stand = stand(plays).await;
        stand.player.set_crossfade(1000);
        stand.player.play(tone_track(), json!(1), false);
        stand.past(400).await;
        // let the old track get ahead again
        tokio::time::sleep(Duration::from_millis(100)).await;
        stand.player.play(tone_track(), json!(2), false);
        // the new stream isn't open yet
        assert!(!silent(&stand.player.take_frame()), "the old track stopped at the skip");
        assert_eq!(stand.player.snapshot().state.position, 0);

        let peaks = stand.peaks().await;
        assert!((96..=104).contains(&peaks.len()), "{} frames", peaks.len());
        assert_eq!(peaks.iter().position(|peak| *peak == 0.0), None, "a silent frame");
        let expected = [
            ("TrackStartEvent", None),
            ("TrackEndEvent", Some("replaced")),
            ("TrackStartEvent", None),
            ("TrackEndEvent", Some("finished")),
        ];
        assert_eq!(kinds(&stand.events().await), expected);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_crossfade_a_skip_cuts_the_old_track() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.past(400).await;
        stand.player.play(tone_track(), json!(2), false);
        assert!(silent(&stand.player.take_frame()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_cleared_next_track_is_not_played() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_next(Some((tone_track(), json!(2))));
        stand.player.set_next(None);
        let frames = stand.to_the_end().await;
        assert!((97..=103).contains(&frames.len()), "{} frames", frames.len());
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None), ("TrackEndEvent", Some("finished"))]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_track_or_a_stop_forgets_the_next_track() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.player.set_next(Some((tone_track(), json!(2))));
        stand.player.play(tone_track(), json!(3), false);
        stand.to_the_end().await;
        let events = stand.events().await;
        let user_data: Vec<&Value> = events.iter().map(|event| &event["track"]["userData"]).collect();
        assert_eq!(user_data, [&json!(1), &json!(1), &json!(3), &json!(3)]);

        stand.player.play(tone_track(), json!(4), false);
        stand.player.set_next(Some((tone_track(), json!(5))));
        stand.player.stop();
        assert_eq!(serde_json::to_value(stand.player.snapshot()).unwrap()["nextTrack"], Value::Null);
        assert_eq!(kinds(&stand.events().await), [("TrackStartEvent", None), ("TrackEndEvent", Some("stopped"))]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_paused_player_is_silent_and_its_position_stands_still() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        stand.past(400).await;
        stand.player.update(None, Some(true), None);
        for _ in 0..30 {
            assert!(silent(&stand.player.take_frame()));
        }
        assert_eq!(stand.player.snapshot().state.position, 400);
        stand.player.update(None, Some(false), None);
        let rest = stand.to_the_end().await;
        assert!((76..=84).contains(&rest.len()), "{} frames after the pause", rest.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn volume_scales_what_is_heard() {
        let stand = stand(plays).await;
        stand.player.play(tone_track(), json!(1), false);
        let full = stand.to_the_end().await.iter().map(peak).fold(0.0, f32::max);
        stand.player.update(Some(50), None, None);
        stand.player.play(tone_track(), json!(1), false);
        let half = stand.to_the_end().await.iter().map(peak).fold(0.0, f32::max);
        // 50 is 0.42 on lavaplayer's curve
        assert!((0.37..=0.47).contains(&(half / full)), "{half} of {full}");

        stand.player.update(Some(0), None, None);
        stand.player.play(tone_track(), json!(1), false);
        assert_eq!(stand.to_the_end().await.len(), 0, "volume 0 is silence");
    }

    #[test]
    fn volume_follows_lavaplayers_curve() {
        let near = |volume: u16, gain: f32| {
            assert!((volume_gain(volume) - gain).abs() < 0.02, "{volume}: {}", volume_gain(volume))
        };
        near(0, 0.0);
        near(50, 0.417);
        near(100, 1.0);
        near(150, 2.46);
        near(300, 4.92);
        near(1000, 16.41);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_player_is_at_lavalinks_defaults() {
        let stand = stand(plays).await;
        stand.player.set_connected(false);
        let player = serde_json::to_value(stand.player.snapshot()).unwrap();
        assert_eq!(player["track"], Value::Null);
        assert_eq!(player["volume"], 100);
        assert_eq!(player["paused"], false);
        assert_eq!(player["filters"], json!({}));
        assert_eq!(player["state"]["connected"], false);
        assert_eq!(player["state"]["ping"], -1);
    }

    fn voice(token: &str) -> VoiceJson {
        VoiceJson {
            token: token.into(),
            // nothing listens here
            endpoint: "127.0.0.1:1".into(),
            session_id: "session".into(),
            channel_id: Some("9".into()),
        }
    }

    /// songbird starts its driver in a task that panics if the runtime is already gone.
    async fn started() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_voice_update_equal_to_the_current_one_is_ignored() {
        let stand = stand(plays).await;
        assert!(stand.player.set_voice(voice("a")));
        assert!(!stand.player.set_voice(voice("a")));
        assert!(stand.player.set_voice(voice("b")));
        assert_eq!(stand.player.snapshot().voice, voice("b"));
        assert!(!stand.player.snapshot().state.connected);
        started().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_ping_is_shown_once_it_is_known() {
        let stand = stand(plays).await;
        let shown = || stand.player.snapshot().state.ping;
        assert!(stand.player.set_voice(voice("a")));
        stand.player.set_connected(true);
        assert_eq!(shown(), -1);
        lock(&stand.player.inner).connection.as_ref().unwrap().ping.store(42, Relaxed);
        assert_eq!((shown(), stand.player.ping()), (42, Some(42)));
        stand.player.set_connected(false);
        assert_eq!((shown(), stand.player.ping()), (-1, None));
        started().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_voice_connection_is_reported_and_may_be_sent_again() {
        let stand = stand(plays).await;
        assert!(stand.player.set_voice(voice("a")));
        stand.player.set_connected(true);
        stand.player.voice_closed(4014, "Disconnected".into(), true);

        assert!(!stand.player.snapshot().state.connected);
        let events = stand.events().await;
        let closed = json!({
            "type": "WebSocketClosedEvent", "guildId": "7", "code": 4014, "reason": "Disconnected", "byRemote": true
        });
        assert_eq!(events, [closed]);
        assert!(stand.player.set_voice(voice("a")));
        started().await;
    }
}
