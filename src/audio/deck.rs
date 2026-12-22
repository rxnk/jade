//! Decodes one track: stream URL in, 20 ms frames of 48 kHz stereo out.
//!
//! `ranged` and `hls` do the reading, symphonia the containers and AAC, songbird the Opus.

use std::{
    io::ErrorKind,
    ops::RangeInclusive,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rubato::{FftFixedIn, Resampler};
use serde::{Deserialize, Serialize};
use songbird::input::{
    AudioStream, Input, LiveInput, Parsed,
    codecs::{get_codec_registry, get_probe},
};
use symphonia::core::{
    audio::{Channels, SampleBuffer},
    codecs::CODEC_TYPE_OPUS,
    errors::{Error as SymphoniaError, SeekErrorKind},
    formats::{SeekMode, SeekTo},
    io::MediaSource,
    meta::{StandardTagKey, Tag},
    units::Time,
};
use tokio::sync::mpsc::{self, error::TryRecvError};

use super::{
    FRAME_LEN, Frame, SAMPLE_RATE, Sound, analysis, ffmpeg,
    filters::{Chain, Filters},
    hls,
    ranged::Ranged,
    worker,
};
use crate::source::{Failure, NOT_PUBLIC, Severity, Stream, client_for};

pub const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Decoded and thrown away before a seek target, since a cold decoder sounds wrong at first. Opus
/// wants 80 ms.
const RUN_UP_MS: u64 = 80;
/// Filter changes blend over 100 ms.
const BLEND_FRAMES: u8 = 5;
/// Anything else is a broken file, and resampling it could take gigabytes.
const SAMPLE_RATES: RangeInclusive<u32> = 4_000..=768_000;

// almost always a frame and handed over once, so boxing it would be a waste
#[allow(clippy::large_enum_variant)]
pub enum DeckRead {
    Frame(Frame),
    Pending,
    Finished,
    Failed(Failure),
}

pub struct Deck {
    frames: mpsc::Receiver<Result<Sound, Failure>>,
    /// The Opus packet behind the last frame.
    packet: Option<Vec<u8>>,
    pub stats: Arc<DeckStats>,
    /// Quiet frames we may still skip at the start.
    quiet_left: usize,
    skipped: u64,
    /// Track frames used since `take_moved`.
    moved: u64,
    filters: Arc<Filters>,
    /// `None` when there's nothing to do.
    chain: Option<Chain>,
    /// The old filters and how far the blend away from them is.
    leaving: Option<(Chain, u8)>,
    started: bool,
    /// The track ran out and the filters have been flushed.
    over: bool,
}

/// Numbers for the log.
#[derive(Debug, Default)]
pub struct DeckStats {
    pub opened: OnceLock<Opened>,
    /// Time spent decoding and resampling, and how many frames came out of it.
    pub busy_us: AtomicU64,
    pub frames: AtomicU64,
    /// 0 until the first packet is decoded.
    pub channels: AtomicU64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Opened {
    pub codec: String,
    /// Before resampling.
    pub sample_rate: u32,
    /// From the request to knowing the format.
    pub open_ms: u64,
}

impl Deck {
    /// Decode `stream` in the background, at most `buffer_frames` ahead. Stops when the deck is
    /// dropped.
    pub fn open(stream: Stream, buffer_frames: usize) -> Deck {
        Deck::open_at(stream, buffer_frames, 0)
    }

    /// Same, but starting `start_ms` in. Past the end of the track the deck just finishes.
    pub fn open_at(stream: Stream, buffer_frames: usize, start_ms: u64) -> Deck {
        let (sender, frames) = mpsc::channel(buffer_frames.max(1));
        let stats = Arc::new(DeckStats::default());
        let found = stats.clone();
        let started = Instant::now();
        // never parse a file from a user link in this process
        if stream.public_only {
            tokio::spawn(worker::run(stream, sender, found, start_ms, started));
        } else {
            tokio::spawn(run(stream, sender, found, start_ms, started));
        }
        Deck {
            frames,
            packet: None,
            stats,
            quiet_left: 0,
            skipped: 0,
            moved: 0,
            filters: Arc::default(),
            chain: None,
            leaving: None,
            started: false,
            over: false,
        }
    }

    /// Skip up to `most` quiet frames at the start.
    pub fn skip_quiet(&mut self, most: usize) {
        self.quiet_left = most;
    }

    /// The Opus packet the last frame came from, if there was one.
    pub fn take_packet(&mut self) -> Option<Vec<u8>> {
        self.packet.take()
    }

    pub fn take_skipped(&mut self) -> u64 {
        std::mem::take(&mut self.skipped)
    }

    /// Track frames used since the last call, skipped ones included. Not one per read when a timescale
    /// is on.
    pub fn take_moved(&mut self) -> u64 {
        std::mem::take(&mut self.moved)
    }

    /// Changes blend in while the track is playing. A change during a blend waits for it to finish, so
    /// call this before every read.
    pub fn set_filters(&mut self, filters: &Arc<Filters>) {
        if self.leaving.is_some() || Arc::ptr_eq(&self.filters, filters) {
            return;
        }
        if self.filters != *filters {
            let new = Chain::new(filters);
            let old = self.chain.take();
            if self.started && !(old.is_none() && new.is_idle()) {
                self.leaving = Some((old.unwrap_or_else(|| Chain::new(&Filters::default())), 0));
            }
            self.chain = (!new.is_idle() || self.leaving.is_some()).then_some(new);
        }
        self.filters = filters.clone();
    }

    /// The next frame with filters applied. Never blocks.
    pub fn read(&mut self) -> DeckRead {
        loop {
            if let Some(frame) = self.filtered() {
                return DeckRead::Frame(frame);
            }
            match self.next() {
                DeckRead::Frame(frame) => {
                    self.started = true;
                    let Some(chain) = &mut self.chain else { return DeckRead::Frame(frame) };
                    // filtered, so the original packet no longer matches
                    self.packet = None;
                    chain.push(&frame);
                    if let Some((old, _)) = &mut self.leaving {
                        old.push(&frame);
                    }
                }
                DeckRead::Finished if !self.over => {
                    self.over = true;
                    self.leaving = None;
                    self.chain.iter_mut().for_each(Chain::finish);
                }
                other => return other,
            }
        }
    }

    fn filtered(&mut self) -> Option<Frame> {
        let chain = self.chain.as_mut()?;
        if self.leaving.is_none() && chain.is_idle() && chain.is_empty() {
            // filters are off and the blend is done
            self.chain = None;
            return None;
        }
        if !chain.has_frame() || self.leaving.as_ref().is_some_and(|(old, _)| !old.has_frame()) {
            return None;
        }
        let mut frame = chain.take()?;
        if let Some((old, done)) = &mut self.leaving {
            let before = old.take()?;
            for (n, (new, old)) in frame.iter_mut().zip(before).enumerate() {
                let x = (f32::from(*done) + (n / 2) as f32 / (FRAME_LEN / 2) as f32) / f32::from(BLEND_FRAMES);
                *new = old + (*new - old) * x;
            }
            *done += 1;
            if *done == BLEND_FRAMES {
                self.leaving = None;
            }
        }
        Some(frame)
    }

    fn next(&mut self) -> DeckRead {
        loop {
            return match self.frames.try_recv() {
                Ok(Ok((frame, _))) if self.quiet_left > 0 && analysis::is_quiet(&frame) => {
                    self.quiet_left -= 1;
                    self.skipped += 1;
                    self.moved += 1;
                    continue;
                }
                Ok(Ok((frame, packet))) => {
                    self.quiet_left = 0;
                    self.moved += 1;
                    self.packet = packet;
                    DeckRead::Frame(frame)
                }
                Ok(Err(failure)) => DeckRead::Failed(failure),
                Err(TryRecvError::Empty) => DeckRead::Pending,
                Err(TryRecvError::Disconnected) => DeckRead::Finished,
            };
        }
    }
}

/// Open `stream` and start decoding it in this process.
pub async fn run(
    stream: Stream,
    sender: mpsc::Sender<Result<Sound, Failure>>,
    stats: Arc<DeckStats>,
    start_ms: u64,
    started: Instant,
) {
    let (parsed, served_from) = match open_input(stream, start_ms).await {
        Ok(opened) => opened,
        Err(failure) => return drop(sender.send(Err(failure)).await),
    };
    let params = parsed.decoder.codec_params();
    let _ = stats.opened.set(Opened {
        codec: get_codec_registry().get_codec(params.codec).map_or("unknown", |codec| codec.short_name).to_string(),
        sample_rate: params.sample_rate.unwrap_or(0),
        open_ms: started.elapsed().as_millis() as u64,
    });
    // symphonia blocks for as long as the track plays, so it gets its own thread and not one of
    // tokio's blocking ones
    let failed = sender.clone();
    let work = move || decode(parsed, sender, &stats, start_ms, served_from);
    if let Err(e) = std::thread::Builder::new().name("jade-deck".into()).spawn(work) {
        let failure = Failure::new(Severity::Fault, "jade could not start a decoder thread", e.to_string());
        drop(failed.send(Err(failure)).await);
    }
}

/// Open the stream and detect its format. HLS starts at the fragment containing `start_ms`, and the
/// second value is where that fragment begins.
async fn open_input(stream: Stream, start_ms: u64) -> Result<(Parsed, Option<u64>), Failure> {
    let failed = |cause: String| Failure::new(Severity::Suspicious, "The stream could not be opened", cause);
    let mut headers = HeaderMap::new();
    for (name, value) in &stream.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            headers.insert(name, value);
        }
    }
    let opening = async {
        let client = client_for(&stream)?;
        // `hls` has no public-only guard, so user links are never read as playlists
        let (input, served_from): (Box<dyn MediaSource>, _) = if hls::is_playlist(&stream.url) && !stream.public_only {
            let (parts, from_ms) = hls::open(&stream.url, headers, start_ms).await?;
            (parts, Some(from_ms))
        } else {
            let mut file = Ranged::open(client.clone(), stream.url.clone(), headers.clone(), stream.length).await?;
            let jumps = file.is_seekable();
            let for_ffmpeg = container_of(file.head().await?).is_some_and(ffmpeg::may_read);
            match playable(Box::new(file)).await {
                Err(cause) if for_ffmpeg => {
                    // A bad index gets read front to back, sound we can't decode goes to ffmpeg
                    let again = Ranged::open(client, stream.url.clone(), headers, stream.length).await?;
                    if jumps && let Ok(opened) = playable(Box::new(again.start_to_end())).await {
                        return Ok((opened, None));
                    }
                    let decoded = ffmpeg::open(stream, start_ms).await.map_err(|e| format!("{cause}; {e}"))?;
                    return Ok((playable(decoded).await.map_err(|_| cause)?, Some(start_ms)));
                }
                // index at the end is missing or refused, read front to back
                Err(_) if jumps => {
                    let file = Ranged::open(client, stream.url, headers, stream.length).await?;
                    return Ok((playable(Box::new(file.start_to_end())).await?, None));
                }
                opened => return Ok((opened?, None)),
            }
        };
        Ok((playable(input).await?, served_from))
    };
    let opened = tokio::time::timeout(OPEN_TIMEOUT, opening).await;
    match opened.map_err(|_| failed("timed out".to_string()))?.map_err(failed)? {
        (Input::Live(LiveInput::Parsed(parsed), _), served_from) => Ok((parsed, served_from)),
        _ => Err(Failure::new(Severity::Fault, "The stream was opened but not parsed", "")),
    }
}

/// What's behind a link.
#[derive(Debug, Serialize, Deserialize)]
pub struct Probed {
    /// lavaplayer's name for the format.
    pub container: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    /// `None` for endless streams.
    pub length_ms: Option<u64>,
}

/// lavaplayer's name for the format, from the first bytes.
fn container_of(head: &[u8]) -> Option<&'static str> {
    Some(match head {
        [0x1A, 0x45, 0xDF, 0xA3, ..] => "matroska/webm",
        [b'f', b'L', b'a', b'C', ..] => "flac",
        [b'O', b'g', b'g', b'S', ..] => "ogg",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => "wav",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "mp4",
        [b'I', b'D', b'3', ..] => "mp3",
        // MPEG sync is eleven set bits, then the layer (0 means AAC)
        [0xFF, second, ..] if second & 0xF6 == 0xF0 => "adts",
        [0xFF, second, ..] if second & 0xE0 == 0xE0 => "mp3",
        _ => return None,
    })
}

/// Look at a link without playing it. Errors match lavaplayer's.
pub async fn probe(stream: Stream) -> Result<Probed, Failure> {
    if stream.public_only { worker::probe(stream).await } else { probe_here(stream).await }
}

pub async fn probe_here(stream: Stream) -> Result<Probed, Failure> {
    let unreachable = |cause: String| match cause {
        cause if cause.contains(NOT_PUBLIC) => {
            Failure::new(Severity::Common, "That address is not on the public internet", cause)
        }
        cause if cause.starts_with("HTTP ") => Failure::new(Severity::Common, "That URL is not playable.", cause),
        cause => Failure::new(Severity::Suspicious, "Connecting to the URL failed.", cause),
    };
    let unknown = |cause: String| Failure::new(Severity::Common, "Unknown file format.", cause);
    let no_sound = |cause: String| {
        Failure::new(Severity::Common, "This file has no sound, or sound in a format jade cannot play.", cause)
    };
    let looking = async {
        let client = client_for(&stream).map_err(unreachable)?;
        let mut file = Ranged::open(client, stream.url.clone(), HeaderMap::new(), None).await.map_err(unreachable)?;
        let head = file.head().await.map_err(unreachable)?;
        let container = container_of(head).ok_or_else(|| unknown("not a kind of file jade knows".to_string()))?;
        let opened = match playable(Box::new(file)).await {
            Err(cause) if ffmpeg::may_read(container) => {
                let length_ms = ffmpeg::probe(stream).await.map_err(|e| no_sound(format!("{cause}; {e}")))?;
                return Ok(Probed { container: container.to_string(), title: None, artist: None, length_ms });
            }
            opened => opened.map_err(no_sound)?,
        };
        let Input::Live(LiveInput::Parsed(mut parsed), _) = opened else {
            return Err(unknown("opened but not parsed".to_string()));
        };
        let mut tag = |key| {
            let find = |tags: &[Tag]| {
                let found = tags.iter().find(|tag| tag.std_key == Some(key)).map(|tag| tag.value.to_string());
                found.filter(|value| !value.trim().is_empty())
            };
            let in_file = parsed.format.metadata().current().and_then(|tags| find(tags.tags()));
            // leading tags such as ID3 turn up when the file is opened
            in_file.or_else(|| parsed.meta.get()?.current().and_then(|tags| find(tags.tags())))
        };
        let (title, artist) = (tag(StandardTagKey::TrackTitle), tag(StandardTagKey::Artist));
        let params = parsed.decoder.codec_params();
        // Fragmented MP4 says 0 and loads as a stream. Read `mehd` or `sidx` if that ever matters.
        let frames = params.n_frames.filter(|frames| *frames > 0);
        let length = frames.zip(params.time_base).map(|(frames, base)| base.calc_time(frames));
        let length_ms = length.map(|time| time.seconds * 1000 + (time.frac * 1000.0) as u64);
        Ok(Probed { container: container.to_string(), title, artist, length_ms })
    };
    let timed_out = |_| Failure::new(Severity::Suspicious, "Connecting to the URL failed.", "timed out");
    tokio::time::timeout(OPEN_TIMEOUT, looking).await.map_err(timed_out)?
}

async fn playable(input: Box<dyn MediaSource>) -> Result<Input, String> {
    let input = Input::Live(LiveInput::Raw(AudioStream { input }), None);
    input.make_playable_async(get_codec_registry(), get_probe()).await.map_err(|e| format!("{e:?}"))
}

/// Seek a fresh stream. Returns how many ms still have to be dropped to land exactly, `Err(None)`
/// if that's past the end.
fn move_to(parsed: &mut Parsed, start_ms: u64, served_from: Option<u64>) -> Result<u64, Option<Failure>> {
    if let Some(from_ms) = served_from {
        return Ok(start_ms.saturating_sub(from_ms));
    }
    if start_ms == 0 {
        return Ok(0);
    }
    let aim = start_ms.saturating_sub(RUN_UP_MS);
    let to = SeekTo::Time { time: Time::from(Duration::from_millis(aim)), track_id: Some(parsed.track_id) };
    match parsed.format.seek(SeekMode::Accurate, to) {
        Ok(seeked) => {
            parsed.decoder.reset();
            // the container lands on a packet slightly before the target
            let before = seeked.required_ts.saturating_sub(seeked.actual_ts);
            let before = parsed.decoder.codec_params().time_base.map(|base| base.calc_time(before));
            Ok(start_ms - aim + before.map_or(0, |time| time.seconds * 1000 + (time.frac * 1000.0) as u64))
        }
        Err(SymphoniaError::SeekError(SeekErrorKind::OutOfRange)) => Err(None),
        Err(SymphoniaError::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => Err(None),
        Err(e) => {
            let message = "The stream could not be moved to that position";
            Err(Some(Failure::new(Severity::Suspicious, message, e.to_string())))
        }
    }
}

fn drop_skipped(ready: &mut Vec<f32>, skip: &mut usize) {
    let cut = (*skip).min(ready.len());
    ready.drain(..cut);
    *skip -= cut;
}

/// Surround downmix gains per ear. Everything is turned down a bit to make room for the centre, and
/// LFE is dropped as usual for stereo.
fn ear_parts(channel: Channels) -> [f32; 2] {
    const LEFT: Channels = Channels::REAR_LEFT.union(Channels::SIDE_LEFT).union(Channels::FRONT_LEFT_CENTRE);
    const RIGHT: Channels = Channels::REAR_RIGHT.union(Channels::SIDE_RIGHT).union(Channels::FRONT_RIGHT_CENTRE);
    match channel {
        Channels::FRONT_LEFT => [0.707, 0.0],
        Channels::FRONT_RIGHT => [0.0, 0.707],
        Channels::LFE1 | Channels::LFE2 => [0.0, 0.0],
        side if LEFT.contains(side) => [0.5, 0.0],
        side if RIGHT.contains(side) => [0.0, 0.5],
        _ => [0.5, 0.5],
    }
}

fn decode(
    mut parsed: Parsed,
    sender: mpsc::Sender<Result<Sound, Failure>>,
    stats: &DeckStats,
    start_ms: u64,
    served_from: Option<u64>,
) {
    let broke = |e: SymphoniaError| Failure::new(Severity::Suspicious, "The stream broke while playing", e.to_string());
    // 96 samples per ms (48 kHz, two channels)
    let mut skip = match move_to(&mut parsed, start_ms, served_from) {
        Ok(ms) => ms as usize * 96,
        Err(None) => return,
        Err(Some(failure)) => return drop(sender.blocking_send(Err(failure))),
    };
    let mut resample: Option<Resample> = None;
    // As long as every packet is 20 ms of 48 kHz Opus, pass them along so an untouched track isn't
    // encoded again
    let mut whole = parsed.decoder.codec_params().codec == CODEC_TYPE_OPUS;
    // one packet at the source rate, and 48 kHz audio not cut into frames yet
    let (mut stereo, mut ready) = (Vec::new(), Vec::new());

    let failure = loop {
        let packet = match parsed.format.next_packet() {
            Ok(packet) => packet,
            // symphonia can't tell a clean end from a cut-off stream, so both end the track
            Err(SymphoniaError::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => break None,
            Err(e) => break Some(broke(e)),
        };
        if packet.track_id() != parsed.track_id {
            continue;
        }
        // only our own work, not waiting for the network or the player
        let working = Instant::now();
        let decoded = match parsed.decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // one bad packet is a click, not a reason to stop
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(e) => break Some(broke(e)),
        };
        let spec = *decoded.spec();
        if !SAMPLE_RATES.contains(&spec.rate) {
            let cause = format!("a sample rate of {} Hz", spec.rate);
            break Some(Failure::new(Severity::Common, "The stream is not something jade can play", cause));
        }
        let mut samples = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        samples.copy_interleaved_ref(decoded);

        stats.channels.store(spec.channels.count() as u64, Relaxed);
        stereo.clear();
        match spec.channels.count() {
            0 => continue,
            1 => stereo.extend(samples.samples().iter().flat_map(|&sample| [sample, sample])),
            2 => stereo.extend_from_slice(samples.samples()),
            n => {
                let parts: Vec<[f32; 2]> = spec.channels.iter().map(ear_parts).collect();
                stereo.extend(samples.samples().chunks_exact(n).flat_map(|frame| {
                    let ear = |ear: usize| frame.iter().zip(&parts).map(|(x, part)| x * part[ear]).sum::<f32>();
                    [ear(0), ear(1)]
                }));
            }
        }
        whole = whole && spec.rate == SAMPLE_RATE && stereo.len() == FRAME_LEN;
        // frames have to line up with packets, so seeks can be up to 20 ms early
        if whole && skip < FRAME_LEN {
            skip = 0;
        }
        let resampled = if spec.rate == SAMPLE_RATE {
            ready.extend_from_slice(&stereo);
            Ok(())
        } else {
            if resample.as_ref().is_none_or(|resample| resample.rate != spec.rate) {
                resample = Resample::new(spec.rate).ok();
            }
            match &mut resample {
                Some(resample) => resample.push(&stereo, &mut ready),
                None => Err(Failure::new(Severity::Fault, "jade cannot resample this stream", spec.rate.to_string())),
            }
        };
        if let Err(failure) = resampled {
            break Some(failure);
        }
        drop_skipped(&mut ready, &mut skip);
        stats.busy_us.fetch_add(working.elapsed().as_micros() as u64, Relaxed);
        stats.frames.fetch_add((ready.len() / FRAME_LEN) as u64, Relaxed);
        let carried = (whole && ready.len() == FRAME_LEN).then(|| packet.buf().to_vec());
        if !send_frames(&mut ready, &sender, carried) {
            return;
        }
    };

    if let Some(resample) = &mut resample {
        let _ = resample.finish(&mut ready);
    }
    drop_skipped(&mut ready, &mut skip);
    // pad the last frame with silence
    ready.resize(ready.len().div_ceil(FRAME_LEN) * FRAME_LEN, 0.0);
    if send_frames(&mut ready, &sender, None)
        && let Some(failure) = failure
    {
        let _ = sender.blocking_send(Err(failure));
    }
}

/// Send all whole frames, blocking while the buffer is full. False once the deck is gone.
fn send_frames(
    ready: &mut Vec<f32>,
    sender: &mpsc::Sender<Result<Sound, Failure>>,
    mut packet: Option<Vec<u8>>,
) -> bool {
    let whole = ready.len() / FRAME_LEN * FRAME_LEN;
    for frame in ready[..whole].as_chunks::<FRAME_LEN>().0 {
        if sender.blocking_send(Ok((*frame, packet.take()))).is_err() {
            return false;
        }
    }
    ready.drain(..whole);
    true
}

/// Resamples stereo to 48 kHz and trims the resampler's delay, so the length stays exact.
struct Resample {
    rate: u32,
    inner: FftFixedIn<f32>,
    input: [Vec<f32>; 2],
    /// Delay left to drop, in frames.
    skip: usize,
    taken: u64,
    given: u64,
}

impl Resample {
    fn new(rate: u32) -> Result<Resample, Failure> {
        let fault = |cause: String| Failure::new(Severity::Fault, "jade cannot resample this stream", cause);
        let inner =
            FftFixedIn::new(rate as usize, SAMPLE_RATE as usize, 1024, 2, 2).map_err(|e| fault(e.to_string()))?;
        let skip = inner.output_delay();
        Ok(Resample { rate, inner, input: Default::default(), skip, taken: 0, given: 0 })
    }

    fn give(&mut self, done: &[Vec<f32>], limit: u64, out: &mut Vec<f32>) {
        let skip = self.skip.min(done[0].len());
        self.skip -= skip;
        let frames = ((done[0].len() - skip) as u64).min(limit) as usize;
        out.extend((skip..skip + frames).flat_map(|n| [done[0][n], done[1][n]]));
        self.given += frames as u64;
    }

    fn push(&mut self, stereo: &[f32], out: &mut Vec<f32>) -> Result<(), Failure> {
        for [left, right] in stereo.as_chunks::<2>().0 {
            self.input[0].push(*left);
            self.input[1].push(*right);
        }
        self.taken += stereo.len() as u64 / 2;
        loop {
            let need = self.inner.input_frames_next();
            if self.input[0].len() < need {
                return Ok(());
            }
            let done = self.inner.process(&[&self.input[0][..need], &self.input[1][..need]], None);
            let done =
                done.map_err(|e| Failure::new(Severity::Fault, "jade could not resample this stream", e.to_string()))?;
            self.give(&done, u64::MAX, out);
            self.input.iter_mut().for_each(|channel| drop(channel.drain(..need)));
        }
    }

    /// Flush the rest, up to the length the input should give.
    fn finish(&mut self, out: &mut Vec<f32>) -> Result<(), Failure> {
        let fault = |e: rubato::ResampleError| {
            Failure::new(Severity::Fault, "jade could not resample this stream", e.to_string())
        };
        let total = self.taken * SAMPLE_RATE as u64 / self.rate as u64;
        let rest = std::mem::take(&mut self.input);
        let done = self.inner.process_partial(Some(&rest), None).map_err(fault)?;
        self.give(&done, total - self.given, out);
        while self.given < total {
            // feeding it nothing pushes out the delay, then silence
            let done = self.inner.process_partial::<Vec<f32>>(None, None).map_err(fault)?;
            self.give(&done, total - self.given, out);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::{
        Router,
        extract::Path,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::get,
    };
    use std::{
        sync::{Arc, Mutex},
        time::Instant,
    };

    /// The `Range` and `X-Test` header of each request.
    pub type Seen = Arc<Mutex<Vec<(String, String)>>>;

    /// Test file server: `/full/NAME`, `/cut/NAME` (first 60%), and `/drop/NAME`, which breaks off at
    /// 60% unless asked to start later.
    pub async fn serve() -> (String, Seen) {
        let seen = Seen::default();
        let log = seen.clone();
        let file = get(move |Path((how, name)): Path<(String, String)>, headers: HeaderMap| async move {
            let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
            log.lock().unwrap().push((header("range"), header("x-test")));
            let path = format!("{}/tests/fixtures/audio/{name}", env!("CARGO_MANIFEST_DIR"));
            let Ok(mut bytes) = std::fs::read(path) else { return StatusCode::NOT_FOUND.into_response() };
            if how == "cut" {
                bytes.truncate(bytes.len() * 6 / 10);
            }
            let range = header("range");
            let asked = range.strip_prefix("bytes=").and_then(|range| range.split_once('-'));
            let from = asked.and_then(|(from, _)| from.parse::<usize>().ok()).unwrap_or(0).min(bytes.len());
            let to = asked.and_then(|(_, to)| to.parse::<usize>().ok()).map_or(bytes.len(), |to| to + 1);
            let total = bytes.len();
            let mut body = bytes[from..to.clamp(from, total)].to_vec();
            if how == "drop" && from == 0 {
                // promise the whole file, then drop the connection
                let promised = [("content-length", body.len().to_string()), ("accept-ranges", "bytes".to_string())];
                body.truncate(total * 6 / 10);
                // wait a bit so the client reads what was sent
                let parts = futures_util::stream::iter([Ok(body), Err(std::io::Error::other("cut"))]);
                let broken = futures_util::StreamExt::then(parts, |part| async {
                    tokio::time::sleep(Duration::from_millis(if part.is_err() { 100 } else { 0 })).await;
                    part
                });
                return (promised, axum::body::Body::from_stream(broken)).into_response();
            }
            if asked.is_none() {
                // Discord's CDN really sends this
                let units = if how == "twice" { "bytes, bytes" } else { "bytes" };
                return ([("accept-ranges", units)], body).into_response();
            }
            let content_range = format!("bytes {from}-{}/{total}", (from + body.len()).saturating_sub(1));
            (StatusCode::PARTIAL_CONTENT, [("content-range", content_range)], body).into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, Router::new().route("/{how}/{name}", file)).into_future());
        (format!("http://{address}"), seen)
    }

    fn stream(url: String) -> Stream {
        Stream {
            url,
            headers: vec![],
            length: None,
            expires_at: Instant::now() + Duration::from_secs(3600),
            public_only: false,
        }
    }

    async fn drain(deck: &mut Deck) -> (Vec<Frame>, Option<Failure>) {
        let (mut frames, started) = (Vec::new(), Instant::now());
        loop {
            match deck.read() {
                DeckRead::Frame(frame) => frames.push(frame),
                DeckRead::Finished => return (frames, None),
                DeckRead::Failed(failure) => return (frames, Some(failure)),
                DeckRead::Pending => {
                    assert!(started.elapsed() < Duration::from_secs(10), "stalled after {} frames", frames.len());
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
    }

    /// The fixtures are 2 s of a 440 Hz sine at half scale.
    fn is_the_tone(frames: &[Frame]) {
        assert!((97..=103).contains(&frames.len()), "{} frames", frames.len());
        let peak = frames.iter().flatten().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        assert!((0.2..=1.0).contains(&peak), "peak {peak}");
        // 440 Hz crosses zero 880 times a second, a wrong sample rate would change that
        let left: Vec<f32> = frames[25..75].iter().flat_map(|frame| frame.iter().step_by(2).copied()).collect();
        let crossings = left.windows(2).filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0)).count();
        assert!((870..=890).contains(&crossings), "{crossings} zero crossings");
        let apart =
            frames[50].as_chunks::<2>().0.iter().map(|[left, right]| (left - right).abs()).fold(0.0f32, f32::max);
        assert!(apart < 0.05, "left and right differ by {apart}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn aac_in_mp4_at_44100_hz_is_resampled_to_48000() {
        let (base, _) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/tone.m4a")), 500)).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_hls_playlist_of_mp4_fragments_plays_as_one_track() {
        let (base, seen) = serve().await;
        let mut stream = stream(format!("{base}/full/hls.m3u8?sig=x"));
        stream.headers = vec![("X-Test".into(), "yes".into())];
        let (frames, failure) = drain(&mut Deck::open(stream, 500)).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
        // playlist, header, five fragments
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 7, "{seen:?}");
        assert!(seen.iter().all(|(range, test)| range.is_empty() && test == "yes"), "{seen:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_hls_fragment_that_cannot_be_fetched_ends_the_track_with_a_failure() {
        let (base, seen) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/hls-broken.m3u8")), 500)).await;
        // stops where the missing fragment would start
        assert!((15..=35).contains(&frames.len()), "{} frames", frames.len());
        assert_eq!(failure.expect("no failure").message, "The stream broke while playing");
        assert_eq!(
            seen.lock().unwrap().len(),
            3 + hls::ATTEMPTS,
            "the missing fragment is tried again before giving up"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_hls_playlist_jade_cannot_read_fails_to_open() {
        let (base, _) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/gone.m3u8")), 500)).await;
        assert!(frames.is_empty());
        assert_eq!(failure.expect("no failure").message, "The stream could not be opened");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn opus_in_webm_is_decoded() {
        let (base, _) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/tone.webm")), 500)).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_deck_told_to_skips_the_quiet_before_its_first_sound() {
        let (base, _) = serve().await;
        // 1.5 s of silence, then 2 s of tone
        let mut deck = Deck::open(stream(format!("{base}/full/tone-late.webm")), 500);
        deck.skip_quiet(500);
        let (frames, failure) = drain(&mut deck).await;
        assert_eq!(failure, None);
        assert!((97..=104).contains(&frames.len()), "{} frames", frames.len());
        assert!(!crate::audio::analysis::is_quiet(&frames[0]), "the first frame is quiet");
        let skipped = deck.take_skipped();
        assert!((72..=78).contains(&skipped), "{skipped} skipped");
        assert_eq!(deck.take_skipped(), 0, "counted once");

        let mut deck = Deck::open(stream(format!("{base}/full/tone-late.webm")), 500);
        deck.skip_quiet(25);
        assert_eq!(drain(&mut deck).await.0.len() + 25, frames.len() + skipped as usize);
        let mut deck = Deck::open(stream(format!("{base}/full/tone-late.webm")), 500);
        assert_eq!(drain(&mut deck).await.0.len(), frames.len() + skipped as usize);
        assert_eq!(deck.take_skipped(), 0);
    }

    /// For each frame, whether its Opus packet came along. Decodes the packet again to check it
    /// matches.
    async fn carried(mut deck: Deck) -> Vec<bool> {
        let mut again = opus2::Decoder::new(SAMPLE_RATE, opus2::Channels::Stereo).unwrap();
        let (mut carried, started) = (Vec::new(), Instant::now());
        loop {
            match deck.read() {
                DeckRead::Frame(frame) => {
                    let packet = deck.take_packet();
                    if let Some(packet) = &packet {
                        assert_eq!(opus2::packet::get_nb_samples(packet, SAMPLE_RATE).unwrap(), FRAME_LEN / 2);
                        let mut decoded = [0.0; FRAME_LEN];
                        again.decode_float(packet, &mut decoded, false).unwrap();
                        let quiet = crate::audio::analysis::is_quiet;
                        // a fresh decoder needs a few packets to settle
                        assert!(carried.len() < 5 || quiet(&frame) == quiet(&decoded), "frame {}", carried.len());
                    }
                    carried.push(packet.is_some());
                }
                DeckRead::Finished => return carried,
                DeckRead::Failed(failure) => panic!("{failure:?}"),
                DeckRead::Pending => {
                    assert!(started.elapsed() < Duration::from_secs(10), "stalled");
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_opus_stream_carries_the_packet_each_frame_was_decoded_from() {
        let (base, _) = serve().await;
        let open = |name: &str, from| Deck::open_at(stream(format!("{base}/full/{name}")), 500, from);
        // everything but the last frame, which is padded with silence
        let whole = carried(open("tone-late.webm", 0)).await;
        assert!(whole.len() >= 170, "{} frames", whole.len());
        assert!(whole[..whole.len() - 1].iter().all(|carried| *carried), "{whole:?}");
        // seeks land within one packet
        let sought = carried(open("tone-late.webm", 1010)).await;
        assert!((whole.len() - 51..=whole.len() - 50).contains(&sought.len()), "{} of {}", sought.len(), whole.len());
        assert!(sought[..sought.len() - 1].iter().all(|carried| *carried), "{sought:?}");
        let mono = carried(open("tone-mono.webm", 0)).await;
        assert!(mono[..mono.len() - 1].iter().all(|carried| *carried), "{mono:?}");
        for name in ["tone.m4a", "tone.flac", "tone-tagged.mp3"] {
            assert!(carried(open(name, 0)).await.iter().all(|carried| !carried), "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mono_is_played_on_both_channels() {
        let (base, _) = serve().await;
        let mut deck = Deck::open(stream(format!("{base}/full/tone-mono.webm")), 500);
        let (frames, failure) = drain(&mut deck).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
        // the Opus decoder always gives stereo
        assert_eq!(deck.stats.channels.load(Relaxed), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_of_known_length_is_asked_for_by_byte_range() {
        let (base, seen) = serve().await;
        let known = Stream { length: Some(32_313), ..stream(format!("{base}/full/tone.webm")) };
        let (frames, _) = drain(&mut Deck::open(known, 500)).await;
        is_the_tone(&frames);
        // the index is at the end, so there's a request for that too
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], ("bytes=0-32312".to_string(), String::new()));
        assert!(seen.iter().all(|(range, _)| range.starts_with("bytes=") && range.ends_with("-32312")), "{seen:?}");
    }

    /// Without ffmpeg this only checks the error.
    #[tokio::test(flavor = "multi_thread")]
    async fn surround_sound_is_decoded_by_ffmpeg() {
        let (base, _) = serve().await;
        for name in ["tone-surround.mp4", "tone-ac3.mp4"] {
            let link = || stream(format!("{base}/full/{name}"));
            if std::process::Command::new("ffmpeg").arg("-version").output().is_err() {
                let failure = probe(link()).await.unwrap_err();
                assert!(failure.cause.contains("ffmpeg could not be started"), "{}", failure.cause);
                continue;
            }
            let length = probe(link()).await.unwrap().length_ms.unwrap();
            assert!((1990..=2100).contains(&length), "{name} {length}");
            let (frames, failure) = drain(&mut Deck::open(link(), 500)).await;
            assert_eq!(failure, None, "{name}");
            is_the_tone(&frames);
            let (frames, _) = drain(&mut Deck::open_at(link(), 500, 1000)).await;
            assert!((48..=54).contains(&frames.len()), "{name} {} frames", frames.len());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_video_is_read_over_a_few_connections_not_one_for_each_hop_between_picture_and_sound() {
        let (base, seen) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/tone-video.mp4")), 500)).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
        let seen = seen.lock().unwrap();
        assert!(seen.len() <= 6, "{} requests: {seen:?}", seen.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_offers_byte_ranges_twice_offers_them() {
        let (base, _) = serve().await;
        for how in ["full", "twice"] {
            let url = format!("{base}/{how}/tone.wav");
            let file = Ranged::open(reqwest::Client::new(), url, Default::default(), None).await.unwrap();
            assert!(file.is_seekable(), "{how}");
        }
    }

    /// Largest jump between two samples. About 0.03 for the tone, a click is much more.
    fn largest_step(frames: &[Frame]) -> f32 {
        let left: Vec<f32> = frames.iter().flat_map(|frame| frame.iter().step_by(2).copied()).collect();
        left.windows(2).map(|pair| (pair[1] - pair[0]).abs()).fold(0.0, f32::max)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn filters_come_and_go_without_a_click_and_the_tracks_packets_come_back() {
        let (base, _) = serve().await;
        let mut deck = Deck::open(stream(format!("{base}/full/tone.webm")), 500);
        let set = |value| Arc::new(Filters::parse(&value).unwrap());
        let nightcore = set(serde_json::json!({"timescale": {"speed": 1.2, "pitch": 1.2}, "volume": 0.8}));
        let bass = set(serde_json::json!({"equalizer": [{"band": 1, "gain": 0.3}]}));
        let none = set(serde_json::json!({}));
        let (mut frames, mut carried, mut moved, started) = (Vec::new(), Vec::new(), 0, Instant::now());
        loop {
            deck.set_filters(match frames.len() {
                0..15 => &none,
                15..35 => &bass,
                35..55 => &nightcore,
                _ => &none,
            });
            match deck.read() {
                DeckRead::Frame(frame) => {
                    frames.push(frame);
                    carried.push(deck.take_packet().is_some());
                }
                DeckRead::Finished => break,
                DeckRead::Failed(failure) => panic!("{failure:?}"),
                DeckRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
            }
            moved += deck.take_moved();
            assert!(started.elapsed() < Duration::from_secs(10), "stalled");
        }
        assert!(carried[..15].iter().all(|carried| *carried) && !carried[15..55].contains(&true), "{carried:?}");
        assert!(carried[70..].iter().all(|carried| *carried), "{carried:?}");
        assert!((100..=102).contains(&moved) && frames.len() < moved as usize, "{moved}, {}", frames.len());
        // leave out the tone's own abrupt start and end
        let step = largest_step(&frames[1..frames.len() - 2]);
        assert!(step < 0.06, "a click: {step}");
    }

    #[test]
    fn the_voice_in_the_centre_of_surround_is_heard_in_both_ears() {
        let film = Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE;
        let film = film | Channels::LFE1 | Channels::REAR_LEFT | Channels::REAR_RIGHT;
        let parts: Vec<_> = film.iter().map(ear_parts).collect();
        assert_eq!(parts, [[0.707, 0.0], [0.0, 0.707], [0.5, 0.5], [0.0, 0.0], [0.5, 0.0], [0.0, 0.5]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_deck_opened_at_a_position_starts_there() {
        let (base, _) = serve().await;
        for name in ["tone.webm", "tone.m4a", "tone-mono.webm"] {
            let (frames, failure) = drain(&mut Deck::open_at(stream(format!("{base}/full/{name}")), 500, 1500)).await;
            assert_eq!(failure, None, "{name}");
            assert!((23..=27).contains(&frames.len()), "{name}: {} frames", frames.len());
            // a cold decoder would fade in
            let peak = |frame: &Frame| frame.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
            assert!(peak(&frames[0]) > 0.9 * peak(&frames[10]), "{name}: fades in from {}", peak(&frames[0]));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_hls_playlist_opened_at_a_position_starts_with_the_fragment_that_holds_it() {
        let (base, seen) = serve().await;
        let (frames, failure) = drain(&mut Deck::open_at(stream(format!("{base}/full/hls.m3u8")), 500, 1200)).await;
        assert_eq!(failure, None);
        // the track is 2043 ms long
        assert!((40..=44).contains(&frames.len()), "{} frames", frames.len());
        // playlist, header, fragments three to five
        assert_eq!(seen.lock().unwrap().len(), 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_position_past_the_end_finishes_with_no_audio() {
        let (base, _) = serve().await;
        for name in ["tone.webm", "tone.m4a", "hls.m3u8"] {
            let (frames, failure) = drain(&mut Deck::open_at(stream(format!("{base}/full/{name}")), 500, 9000)).await;
            assert_eq!((frames.len(), failure), (0, None), "{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_that_breaks_is_picked_up_where_it_broke() {
        let (base, seen) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/drop/tone.m4a")), 500)).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 2 && seen[1..].iter().all(|(range, _)| range.starts_with("bytes=")), "{seen:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_streams_headers_are_sent_and_one_that_is_not_valid_http_is_skipped() {
        let (base, seen) = serve().await;
        let headers = vec![("X-Test".into(), "1".into()), ("Bad Name".into(), "x\ny".into())];
        let (frames, failure) =
            drain(&mut Deck::open(Stream { headers, ..stream(format!("{base}/full/tone.webm")) }, 500)).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
        // no range on the first request, the length wasn't known yet
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], (String::new(), "1".to_string()));
        assert!(seen.iter().all(|(_, test)| test == "1"), "{seen:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_url_that_answers_404_fails() {
        let (base, _) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/missing.webm")), 500)).await;
        let failure = failure.expect("no failure");
        assert!(frames.is_empty());
        assert_eq!(failure.severity, Severity::Suspicious);
        assert!(failure.cause.contains("404"), "{failure:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn something_that_is_not_audio_fails() {
        let (base, _) = serve().await;
        let (frames, failure) = drain(&mut Deck::open(stream(format!("{base}/full/not-audio.txt")), 500)).await;
        assert!(frames.is_empty());
        assert_eq!(failure.expect("no failure").severity, Severity::Suspicious);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreachable_host_fails() {
        let (frames, failure) = drain(&mut Deck::open(stream("http://127.0.0.1:1/x.webm".into()), 500)).await;
        assert!(frames.is_empty());
        assert_eq!(failure.expect("no failure").severity, Severity::Suspicious);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn decoding_waits_when_the_buffer_is_full_and_goes_on_when_it_has_room() {
        let (base, _) = serve().await;
        let mut deck = Deck::open(stream(format!("{base}/full/tone.webm")), 10);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(deck.frames.len(), 10);
        let (frames, failure) = drain(&mut deck).await;
        assert_eq!(failure, None);
        is_the_tone(&frames);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_cut_short_gives_the_frames_before_the_cut_and_no_panic() {
        let (base, _) = serve().await;
        for name in ["tone.webm", "tone.m4a"] {
            let (frames, _) = drain(&mut Deck::open(stream(format!("{base}/cut/{name}")), 500)).await;
            assert!(frames.len() < 97, "{name}: {} frames", frames.len());
        }
        let (frames, _) = drain(&mut Deck::open(stream(format!("{base}/cut/tone.webm")), 500)).await;
        assert!(frames.len() > 30, "{} frames", frames.len());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_deck_stops_the_decoder() {
        let (base, _) = serve().await;
        let (parsed, _) = open_input(stream(format!("{base}/full/tone.webm")), 0).await.unwrap();
        let (sender, mut frames) = mpsc::channel(4);
        let decoder = tokio::task::spawn_blocking(move || decode(parsed, sender, &DeckStats::default(), 0, None));
        frames.recv().await.unwrap().unwrap();
        drop(frames);
        tokio::time::timeout(Duration::from_secs(2), decoder).await.expect("the decoder kept running").unwrap();
    }

    async fn measure(mut deck: Deck) -> (usize, Option<Failure>, Duration) {
        let (mut frames, started) = (0, Instant::now());
        loop {
            match deck.read() {
                DeckRead::Frame(_) => frames += 1,
                DeckRead::Finished => return (frames, None, started.elapsed()),
                DeckRead::Failed(failure) => return (frames, Some(failure), started.elapsed()),
                DeckRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        }
    }

    /// `cargo test live_ -- --ignored --nocapture`. Go easy on this one, it downloads whole tracks and
    /// YouTube blocks IPs for that.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_youtube_tracks_decode_to_their_full_length() {
        use crate::source::{Source, tests::info, youtube::YouTube};
        let youtube = YouTube::new();
        for (id, seconds) in [("jNQXAC9IVRw", 19), ("kJQP7kiw5Fk", 282)] {
            let track = crate::track::TrackInfo { identifier: id.into(), ..info("youtube") };
            let resolving = Instant::now();
            let stream = youtube.stream(&track).await.unwrap();
            let resolved = resolving.elapsed();
            let (frames, failure, took) = measure(Deck::open(stream, 500)).await;
            println!(
                "{id}: resolved in {resolved:?}, {frames} frames ({} s) decoded in {took:?}, failure {failure:?}",
                frames / 50
            );
            assert_eq!(failure, None);
            assert!((seconds * 50 - 100..=seconds * 50 + 100).contains(&frames), "{id}: {frames} frames");
        }
    }

    /// Seek speed and end position on real tracks. `cargo test live_seek -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_seeks_are_quick_and_land_where_asked() {
        use crate::source::{LoadResult, Source, soundcloud::SoundCloud, tests::info, youtube::YouTube};
        // 2 minutes in, then ten seconds before the end
        let track = crate::track::TrackInfo { identifier: "kJQP7kiw5Fk".into(), ..info("youtube") };
        let stream = YouTube::new().stream(&track).await.unwrap();
        let soundcloud = SoundCloud::new();
        let Some(LoadResult::Search(tracks)) = soundcloud.load("scsearch:lofi beats").await else {
            panic!("no results")
        };
        let plays = |t: &&crate::track::Track| t.info.identifier.starts_with("A:") && t.info.length > 120_000;
        let found = tracks.iter().find(plays).expect("no track that plays");
        let hls = soundcloud.stream(&found.info).await.unwrap();
        for (name, stream, length) in [("youtube", stream, 282_000), ("soundcloud", hls, found.info.length)] {
            for position in [120_000, length - 10_000] {
                let (mut deck, started, mut frames, mut first) =
                    (Deck::open_at(stream.clone(), 500, position), Instant::now(), 0, None);
                let failure = loop {
                    match deck.read() {
                        DeckRead::Frame(_) => frames += 1,
                        DeckRead::Finished => break None,
                        DeckRead::Failed(failure) => break Some(failure),
                        DeckRead::Pending => tokio::time::sleep(Duration::from_millis(1)).await,
                    }
                    if frames == 50 && first.is_none() {
                        first = Some(started.elapsed());
                    }
                    if frames == 100 && position == 120_000 {
                        break None;
                    }
                };
                println!(
                    "{name}: seek to {} s: first second ready in {first:?}, {frames} frames, failure {failure:?}",
                    position / 1000
                );
                assert_eq!(failure, None);
                assert!(first.is_some_and(|first| first < Duration::from_secs(3)), "{name}: slow seek");
                if position != 120_000 {
                    assert!((400..=600).contains(&frames), "{name}: {frames} frames in the last ten seconds");
                }
            }
        }
    }

    /// What the analyzer finds on real tracks. `cargo test live_analysis -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_analysis_finds_where_real_tracks_start_and_end() {
        use crate::audio::analysis::{is_quiet, level, sound_ends};
        use crate::source::{Source, tests::info, youtube::YouTube};
        let youtube = YouTube::new();
        let ids =
            std::env::var("JADE_LIVE_IDS").unwrap_or_else(|_| "kJQP7kiw5Fk:282 4NRXx6U8ABQ:263 9bZkp7q19f0:253".into());
        for (id, seconds) in ids.split_whitespace().filter_map(|pair| pair.split_once(':')) {
            let length = seconds.parse::<u64>().unwrap() * 1000;
            let track = crate::track::TrackInfo { identifier: id.into(), ..info("youtube") };
            let stream = youtube.stream(&track).await.unwrap();
            let mut start = Deck::open(stream.clone(), 500);
            let mut quiet = 0;
            while quiet < 500 {
                match start.read() {
                    DeckRead::Frame(frame) if is_quiet(&frame) => quiet += 1,
                    DeckRead::Pending => tokio::time::sleep(Duration::from_millis(2)).await,
                    _ => break,
                }
            }
            // how many packets survive after a seek
            let mut middle = Deck::open_at(stream.clone(), 500, 60_000);
            let (mut read, mut carried, mut bytes) = (0, 0, 0);
            while read < 500 {
                match middle.read() {
                    DeckRead::Frame(_) => {
                        read += 1;
                        let packet = middle.take_packet();
                        carried += usize::from(packet.is_some());
                        bytes += packet.map_or(0, |packet| packet.len());
                    }
                    DeckRead::Pending => tokio::time::sleep(Duration::from_millis(2)).await,
                    _ => break,
                }
            }
            println!("{id}: {carried} of {read} frames carry their packet, {} kbps", bytes * 8 / 10_000);
            assert_eq!(carried, read, "{id}: frames without a packet");
            let from = length.saturating_sub(20_000);
            let (frames, failure) = drain(&mut Deck::open_at(stream, 500, from)).await;
            assert_eq!(failure, None);
            let levels: Vec<f32> = frames.iter().map(level).collect();
            let ends = sound_ends(&levels).map(|frames| from + frames as u64 * 20);
            let loudest = levels.iter().copied().fold(f32::MIN, f32::max);
            println!(
                "{id}: {} ms quiet at the start; last 20 s: {} frames, loudest {loudest:.1} dB, last frame {:.1} dB, sound ends at {ends:?} of {length}",
                quiet * 20,
                levels.len(),
                levels.last().copied().unwrap_or(0.0)
            );
            assert!(ends.is_some_and(|ends| ends > from && ends <= length + 2000), "{id}: {ends:?}");
        }
    }

    /// `cargo test live_soundcloud -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_soundcloud_tracks_decode_to_their_full_length() {
        use crate::source::{LoadResult, Source, soundcloud::SoundCloud};
        let soundcloud = SoundCloud::new();
        let Some(LoadResult::Search(tracks)) = soundcloud.load("scsearch:lofi beats").await else {
            panic!("no results")
        };
        let short = |t: &&crate::track::Track| t.info.identifier.starts_with("A:") && t.info.length < 400_000;
        let track = tracks.iter().find(short).expect("no short track that plays");
        let resolving = Instant::now();
        let stream = soundcloud.stream(&track.info).await.unwrap();
        let resolved = resolving.elapsed();
        let (frames, failure, took) = measure(Deck::open(stream, 500)).await;
        let expected = (track.info.length / 20) as usize;
        println!(
            "{}: resolved in {resolved:?}, {frames} frames of {expected} decoded in {took:?}, failure {failure:?}",
            track.info.title
        );
        assert_eq!(failure, None);
        assert!((expected.saturating_sub(100)..=expected + 100).contains(&frames), "{frames} frames of {expected}");
    }

    /// `cargo test live_a_live_stream -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs the network"]
    async fn live_a_live_stream_goes_on_playing() {
        use crate::source::{LoadResult, Source, youtube::YouTube};
        let youtube = YouTube::new();
        let Some(LoadResult::Search(found)) = youtube.load("ytsearch:lofi hip hop radio live 24/7").await else {
            panic!("no search result")
        };
        let live = found.into_iter().find(|track| track.info.is_stream).expect("a live stream among the results");
        let started = Instant::now();
        let mut deck = Deck::open(youtube.stream(&live.info).await.unwrap(), 150);
        let (mut frames, mut loud, mut first) = (0u64, 0u64, None);
        // real time, 50 frames a second
        let mut ticks = tokio::time::interval(Duration::from_millis(20));
        while started.elapsed() < Duration::from_secs(45) {
            ticks.tick().await;
            match deck.read() {
                DeckRead::Frame(frame) => {
                    first.get_or_insert(started.elapsed());
                    frames += 1;
                    loud += u64::from(!analysis::is_quiet(&frame));
                }
                DeckRead::Pending => {}
                DeckRead::Finished => panic!("over after {frames} frames"),
                DeckRead::Failed(failure) => panic!("{failure:?} after {frames} frames"),
            }
        }
        println!("{}: first sound {first:?}, {frames} frames, {loud} not quiet, {:?}", live.info.title, deck.stats);
        assert!(frames * 20 >= 41_000, "{frames} frames in 45 s");
        assert!(loud > frames / 2);
    }

    /// `JADE_LIVE_URL=... cargo test live_ -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs JADE_LIVE_URL"]
    async fn live_a_url_decodes() {
        let Ok(url) = std::env::var("JADE_LIVE_URL") else { return };
        let length = std::env::var("JADE_LIVE_LENGTH").ok().and_then(|length| length.parse().ok());
        let (frames, failure, took) = measure(Deck::open(Stream { length, ..stream(url) }, 500)).await;
        println!("{frames} frames ({} s) decoded in {took:?}, failure {failure:?}", frames / 50);
        assert_eq!(failure, None);
        assert!(frames > 0);
    }

    #[test]
    fn resampling_gives_exactly_the_length_the_rates_imply() {
        // uneven chunks, like a real decoder
        let mut resample = Resample::new(44_100).unwrap();
        let mut out = Vec::new();
        let second: Vec<f32> = (0..44_100).flat_map(|n| [(n as f32 * 0.0627).sin() * 0.5; 2]).collect();
        for piece in second.chunks(2 * 1000) {
            resample.push(piece, &mut out).unwrap();
        }
        resample.finish(&mut out).unwrap();
        assert_eq!(out.len(), 2 * 48_000);
        // the delay is trimmed, so the tone starts right away
        assert!(out[..200].iter().any(|sample| sample.abs() > 0.1));
    }
}
