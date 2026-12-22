//! The voice connection, through songbird.
//!
//! songbird gets one endless stream of Opus packets and sends them as they are. An untouched track
//! keeps its original packets, only frames we changed are encoded here.

use std::{
    future::Future,
    io::{self, Read, Seek, SeekFrom},
    num::NonZeroU64,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicI32, AtomicI64, Ordering::Relaxed},
    },
};

use async_trait::async_trait;
use songbird::{
    ConnectionInfo, CoreEvent, Driver, EventContext, EventHandler,
    events::context_data::DisconnectReason,
    input::{AudioStream, Input, LiveInput},
};
use symphonia::core::io::MediaSource;

use crate::{
    api::model::VoiceJson,
    audio::{FRAME_LEN, Frame, OPUS_SILENCE, SAMPLE_RATE, Sound},
    metrics::FRAMES_ENCODED,
    player::Player,
    source::{Failure, Severity},
};

/// Header of songbird's DCA format. After it, every packet follows its length.
const HEADER: &str = r#"{"dca":{"version":1,"tool":{"name":"jade","version":"1"}},"opus":{"mode":"music","sample_rate":48000,"frame_size":960,"vbr":true,"channels":2}}"#;
/// For audio we encode. Twice what YouTube serves, so the second encode isn't audible.
pub const BITRATE: i32 = 256_000;
pub const MAX_BITRATE: i32 = 384_000;
/// The maximum. 7 would be 30% cheaper, but we rarely encode.
const COMPLEXITY: i32 = 10;
/// Keep encoding for 100 ms before going back to original packets. Decoders carry state over, so a
/// sudden switch is audible.
const SETTLE_FRAMES: u8 = 5;

pub struct Voice {
    driver: Driver,
    user_id: u64,
    guild_id: u64,
    /// Written by songbird, see `Config::ws_ping`.
    pub ping: Arc<AtomicI64>,
}

impl Voice {
    /// Needs a tokio runtime, songbird starts tasks here.
    pub fn new(user_id: u64, guild_id: u64, player: Weak<Player>, bitrate: Arc<AtomicI32>) -> Voice {
        let config = config();
        let ping = config.ws_ping.clone();
        let mut driver = Driver::new(config);
        for event in [CoreEvent::DriverConnect, CoreEvent::DriverReconnect, CoreEvent::DriverDisconnect] {
            driver.add_global_event(event.into(), Watch(player.clone()));
        }
        driver.play_only_input(input(move || player.upgrade().map(|player| player.take_sound()), bitrate));
        Voice { driver, user_id, guild_id, ping }
    }

    /// Resolves once connected or failed.
    pub fn connect(&mut self, voice: &VoiceJson) -> impl Future<Output = Result<(), Failure>> + Send + 'static {
        let id = |text: Option<&str>| text.and_then(|text| text.parse::<NonZeroU64>().ok());
        let ids =
            id(voice.channel_id.as_deref()).zip(NonZeroU64::new(self.guild_id)).zip(NonZeroU64::new(self.user_id));
        let connecting = ids.map(|((channel_id, guild_id), user_id)| {
            self.driver.connect(ConnectionInfo {
                channel_id: channel_id.into(),
                endpoint: voice.endpoint.clone(),
                guild_id: guild_id.into(),
                session_id: voice.session_id.clone(),
                token: voice.token.clone(),
                user_id: user_id.into(),
            })
        });
        async move {
            let Some(connecting) = connecting else {
                let cause = "channelId, the guild id and the user id must be numbers above 0";
                return Err(Failure::new(Severity::Common, "The voice update is incomplete", cause));
            };
            let failed = |e: songbird::error::ConnectionError| {
                Failure::new(Severity::Suspicious, "The voice connection failed", e.to_string())
            };
            connecting.await.map_err(failed)
        }
    }

    pub fn leave(&mut self) {
        self.driver.leave();
    }
}

fn config() -> songbird::Config {
    let config = songbird::Config::default();
    // songbird's shared scheduler dies with the runtime that made it, and each test has its own
    #[cfg(test)]
    let config = config.scheduler(songbird::driver::Scheduler::default());
    config
}

/// Code, reason and whether Discord closed it. `None` if we did.
fn closed(reason: Option<DisconnectReason>) -> Option<(u16, String, bool)> {
    match reason {
        // we left, or a newer connection replaced this one
        Some(DisconnectReason::Requested | DisconnectReason::AttemptDiscarded) => None,
        Some(DisconnectReason::WsClosed(Some(code))) => Some((code as u16, format!("{code:?}"), true)),
        // 1006 = no close frame
        Some(other) => Some((1006, format!("{other:?}"), false)),
        None => Some((1006, "Unknown".into(), false)),
    }
}

struct Watch(Weak<Player>);

#[async_trait]
impl EventHandler for Watch {
    async fn act(&self, context: &EventContext<'_>) -> Option<songbird::Event> {
        let player = self.0.upgrade()?;
        match context {
            EventContext::DriverConnect(_) | EventContext::DriverReconnect(_) => player.set_connected(true),
            EventContext::DriverDisconnect(data) => {
                if let Some((code, reason, by_remote)) = closed(data.reason) {
                    player.voice_closed(code, reason, by_remote);
                }
            }
            _ => {}
        }
        None
    }
}

fn input(next: impl FnMut() -> Option<Sound> + Send + Sync + 'static, bitrate: Arc<AtomicI32>) -> Input {
    let stream = AudioStream { input: Box::new(Reader::new(next, bitrate)) as Box<dyn MediaSource> };
    Input::Live(LiveInput::Raw(stream), None)
}

/// `next` as a DCA stream.
struct Reader<F> {
    next: F,
    /// The mutex is only there to make it `Sync`.
    encoder: Mutex<opus2::Encoder>,
    bitrate: Arc<AtomicI32>,
    encoding: bool,
    /// How many original packets still get encoded.
    settling: u8,
    last: Frame,
    /// The header, then one packet at a time.
    chunk: Vec<u8>,
    /// How much of `chunk` has been read.
    at: usize,
}

impl<F: FnMut() -> Option<Sound>> Reader<F> {
    fn new(next: F, bitrate: Arc<AtomicI32>) -> Reader<F> {
        // low delay, because the encoder's delay is how far audio shifts when switching to or from
        // original packets
        let mut encoder = opus2::Encoder::new(SAMPLE_RATE, opus2::Channels::Stereo, opus2::Application::LowDelay)
            .expect("libopus has an encoder for 48 kHz stereo");
        let _ = encoder.set_complexity(COMPLEXITY);
        let mut chunk = b"DCA1".to_vec();
        chunk.extend_from_slice(&(HEADER.len() as u32).to_le_bytes());
        chunk.extend_from_slice(HEADER.as_bytes());
        Reader {
            next,
            encoder: Mutex::new(encoder),
            bitrate,
            encoding: false,
            settling: 0,
            last: [0.0; FRAME_LEN],
            chunk,
            at: 0,
        }
    }

    fn encode(&mut self, frame: &Frame) -> Vec<u8> {
        let encoder = self.encoder.get_mut().unwrap_or_else(PoisonError::into_inner);
        // no Opus frame is bigger
        let mut packet = vec![0; 1275];
        let _ = encoder.set_bitrate(opus2::Bitrate::Bits(self.bitrate.load(Relaxed)));
        // The listener's decoder was following the original encoder. Start clean, warm up with the
        // previous frame, and don't predict from anything before this one
        if !self.encoding {
            let _ = encoder.reset_state();
            let _ = encoder.encode_float(&self.last, &mut packet);
        }
        let _ = encoder.set_prediction_disabled(!self.encoding);
        self.encoding = true;
        FRAMES_ENCODED.fetch_add(1, Relaxed);
        match encoder.encode_float(frame, &mut packet) {
            Ok(length) if length > 0 => {
                packet.truncate(length);
                packet
            }
            _ => OPUS_SILENCE.to_vec(),
        }
    }
}

impl<F: FnMut() -> Option<Sound>> Read for Reader<F> {
    /// Never returns more than one packet. songbird buffers whatever it gets, and a frame taken early
    /// would throw off the position.
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() {
            let Some((frame, packet)) = (self.next)() else { return Ok(0) };
            let packet = match packet.filter(|packet| !packet.is_empty()) {
                Some(silence) if silence == OPUS_SILENCE => {
                    (self.encoding, self.settling) = (false, SETTLE_FRAMES);
                    silence
                }
                Some(_) if self.settling > 0 => {
                    self.settling -= 1;
                    self.encode(&frame)
                }
                Some(packet) => {
                    self.encoding = false;
                    packet
                }
                None => {
                    self.settling = SETTLE_FRAMES;
                    self.encode(&frame)
                }
            };
            self.last = frame;
            self.chunk.clear();
            self.chunk.extend_from_slice(&(packet.len() as u16).to_le_bytes());
            self.chunk.extend_from_slice(&packet);
            self.at = 0;
        }
        let count = buffer.len().min(self.chunk.len() - self.at);
        buffer[..count].copy_from_slice(&self.chunk[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

impl<F> Seek for Reader<F> {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl<F: FnMut() -> Option<Sound> + Send + Sync> MediaSource for Reader<F> {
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
    use songbird::input::{
        Parsed,
        codecs::{get_codec_registry, get_probe},
    };
    use symphonia::core::codecs::CODEC_TYPE_OPUS;

    /// Takes one packet per frame, like songbird's mixer.
    async fn parsed(next: impl FnMut() -> Option<Sound> + Send + Sync + 'static) -> Parsed {
        parsed_at(next, Arc::new(AtomicI32::new(BITRATE))).await
    }

    async fn parsed_at(next: impl FnMut() -> Option<Sound> + Send + Sync + 'static, bitrate: Arc<AtomicI32>) -> Parsed {
        let playable = input(next, bitrate).make_playable_async(get_codec_registry(), get_probe()).await.unwrap();
        let Input::Live(LiveInput::Parsed(parsed), _) = playable else { panic!("not parsed") };
        parsed
    }
    use songbird::model::CloseCode;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    fn frame(value: f32) -> Frame {
        [value; FRAME_LEN]
    }

    /// 440 Hz at half scale.
    fn tone() -> Frame {
        std::array::from_fn(|n| ((n / 2) as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.5)
    }

    #[tokio::test]
    async fn a_packet_goes_out_untouched_and_a_bare_frame_is_encoded() {
        let mut sounds = vec![(tone(), Some(vec![0xf8, 0xff, 0xfe]))];
        sounds.extend(std::iter::repeat_n((tone(), None), 20));
        let mut sounds = sounds.into_iter();
        let mut parsed = parsed(move || sounds.next()).await;
        assert_eq!(parsed.decoder.codec_params().codec, CODEC_TYPE_OPUS);
        assert_eq!(parsed.format.next_packet().unwrap().buf(), [0xf8, 0xff, 0xfe]);

        let mut decoder = opus2::Decoder::new(SAMPLE_RATE, opus2::Channels::Stereo).unwrap();
        let mut heard = [0.0; FRAME_LEN];
        for at in 0..20u64 {
            let packet = parsed.format.next_packet().unwrap();
            // songbird only accepts 20 ms packets
            assert_eq!(opus2::packet::get_nb_samples(packet.buf(), SAMPLE_RATE).unwrap(), FRAME_LEN / 2);
            assert_eq!((packet.ts(), packet.dur()), ((at + 1) * 960, 960));
            decoder.decode_float(packet.buf(), &mut heard, false).unwrap();
        }
        let power = |frame: &Frame| frame.iter().map(|sample| sample * sample).sum::<f32>() / FRAME_LEN as f32;
        assert!((power(&heard) / power(&tone()) - 1.0).abs() < 0.1, "{} of {}", power(&heard), power(&tone()));
        assert!(parsed.format.next_packet().is_err(), "more packets than sounds");
    }

    #[tokio::test]
    async fn a_new_bitrate_counts_from_the_next_frame() {
        // noise, because a tone needs few bits at any rate
        let mut seed = 1u32;
        let noise = move || {
            let frame: Frame = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                seed as f32 / u32::MAX as f32 - 0.5
            });
            Some((frame, None))
        };
        let bitrate = Arc::new(AtomicI32::new(BITRATE));
        let mut parsed = parsed_at(noise, bitrate.clone()).await;
        let mut kbps = || (0..50).map(|_| parsed.format.next_packet().unwrap().buf().len() * 8).sum::<usize>() / 1000;
        let usual = kbps();
        bitrate.store(MAX_BITRATE, Relaxed);
        let raised = kbps();
        assert!(usual.abs_diff(256) < 30 && raised.abs_diff(384) < 40, "{usual} then {raised}");
    }

    /// Decodes the output like a listener would, and gives the loudness of each 2.5 ms relative to the
    /// tone.
    #[tokio::test]
    async fn a_listener_hears_no_gap_where_encoding_takes_over_or_hands_back() {
        let mut source = opus2::Encoder::new(SAMPLE_RATE, opus2::Channels::Stereo, opus2::Application::Audio).unwrap();
        let mut deck = opus2::Decoder::new(SAMPLE_RATE, opus2::Channels::Stereo).unwrap();
        let track: Vec<Sound> = (0..60)
            .map(|at| {
                let tone: Frame = std::array::from_fn(|n| {
                    ((at * FRAME_LEN / 2 + n / 2) as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin()
                        * 0.5
                });
                let (mut packet, mut frame) = (vec![0; 1275], [0.0; FRAME_LEN]);
                let length = source.encode_float(&tone, &mut packet).unwrap();
                packet.truncate(length);
                deck.decode_float(&packet, &mut frame, false).unwrap();
                // the middle second is changed, so it has to be encoded
                (frame, (!(20..40).contains(&at)).then_some(packet))
            })
            .collect();
        let mut sounds = track.into_iter();
        let mut parsed = parsed(move || sounds.next()).await;

        let mut listener = opus2::Decoder::new(SAMPLE_RATE, opus2::Channels::Stereo).unwrap();
        let mut heard = Vec::new();
        while let Ok(packet) = parsed.format.next_packet() {
            let mut frame = [0.0; FRAME_LEN];
            listener.decode_float(packet.buf(), &mut frame, false).unwrap();
            heard.extend_from_slice(&frame);
        }
        assert_eq!(heard.len(), 60 * FRAME_LEN);
        let level =
            |piece: &[f32]| (piece.iter().map(|sample| sample * sample).sum::<f32>() / piece.len() as f32).sqrt();
        // the encoder needs a few frames to settle
        let own = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
        for (at, piece) in heard.chunks(240).enumerate().skip(16) {
            assert!(level(piece) > own * 0.6, "a gap {} ms in: {} of {own}", at * 5 / 2, level(piece));
        }
    }

    #[tokio::test]
    async fn a_tracks_packets_are_passed_on_only_once_what_came_before_them_was_theirs_too() {
        let own = || (tone(), Some(vec![0xaa; 40]));
        let mut sounds = vec![(tone(), Some(OPUS_SILENCE.to_vec()))];
        sounds.extend(std::iter::repeat_with(own).take(8));
        sounds.push((tone(), None));
        sounds.extend(std::iter::repeat_with(own).take(8));
        let mut sounds = sounds.into_iter();
        let mut parsed = parsed(move || sounds.next()).await;
        let passed: Vec<bool> =
            std::iter::from_fn(|| parsed.format.next_packet().ok()).map(|packet| *packet.buf() == [0xaa; 40]).collect();
        // after silence or an encoded frame, five more get encoded
        let expected = [vec![false; 6], vec![true; 3], vec![false; 6], vec![true; 3]].concat();
        assert_eq!(passed, expected);
    }

    #[test]
    fn a_lost_connection_is_told_apart_from_one_jade_ended() {
        assert_eq!(closed(Some(DisconnectReason::Requested)), None);
        assert_eq!(closed(Some(DisconnectReason::AttemptDiscarded)), None);
        let kicked = closed(Some(DisconnectReason::WsClosed(Some(CloseCode::Disconnected))));
        assert_eq!(kicked, Some((4014, "Disconnected".to_string(), true)));
        let invalid = closed(Some(DisconnectReason::WsClosed(Some(CloseCode::SessionInvalid))));
        assert_eq!(invalid, Some((4006, "SessionInvalid".to_string(), true)));
        assert_eq!(closed(Some(DisconnectReason::TimedOut)), Some((1006, "TimedOut".to_string(), false)));
        assert_eq!(closed(None), Some((1006, "Unknown".to_string(), false)));
    }

    #[tokio::test]
    async fn a_voice_update_without_a_channel_does_not_connect() {
        let mut voice = Voice::new(1, 7, Weak::new(), Arc::new(AtomicI32::new(BITRATE)));
        let update = VoiceJson { token: "t".into(), endpoint: "e".into(), session_id: "s".into(), channel_id: None };
        let failure = voice.connect(&update).await.unwrap_err();
        assert_eq!(failure.message, "The voice update is incomplete");
    }

    /// The position depends on this. The real mixer needs a voice connection, so this only drives the
    /// reader it uses.
    #[tokio::test]
    async fn songbird_takes_one_frame_for_each_packet_it_sends() {
        let taken = Arc::new(AtomicUsize::new(0));
        let count = taken.clone();
        let frames = move || {
            count.fetch_add(1, SeqCst);
            Some((frame(0.5), None))
        };
        let mut parsed = parsed(frames).await;
        assert_eq!(taken.load(SeqCst), 0, "frames taken before any was sent");

        for sent in 1..=500 {
            let packet = parsed.format.next_packet().unwrap();
            assert!(!packet.buf().is_empty());
            assert_eq!(taken.load(SeqCst), sent, "frames taken after {sent} packets");
        }
    }
}
