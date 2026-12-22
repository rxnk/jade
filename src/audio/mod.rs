//! 20 ms frames of 48 kHz stereo `f32`.

pub mod analysis;
pub mod deck;
pub mod ffmpeg;
pub mod filters;
pub mod hls;
pub mod mix;
pub mod ranged;
pub mod worker;

pub const SAMPLE_RATE: u32 = 48_000;
/// 960 samples for two channels, interleaved.
pub const FRAME_LEN: usize = 1920;
pub type Frame = [f32; FRAME_LEN];

/// A frame, plus its original Opus packet if nothing touched it. Those are sent as they are.
pub type Sound = (Frame, Option<Vec<u8>>);
pub const OPUS_SILENCE: [u8; 3] = [0xf8, 0xff, 0xfe];
