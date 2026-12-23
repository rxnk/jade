//! Lavalink's filters.
//!
//! Same settings and defaults, but not always the same maths. lavadsp's karaoke disappears on a
//! mono speaker, its rotation mutes one ear and its tremolo flips the wave, so those are done
//! differently here. `pluginFilters` adds three of jade's own: tone, muffle and reverb.

use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, TAU};

use realfft::{RealFftPlanner, num_complex::Complex};
use rubato::{
    Resampler, SincFixedOut, SincInterpolationParameters, SincInterpolationType, WindowFunction, calculate_cutoff,
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;

use super::{FRAME_LEN, Frame, SAMPLE_RATE};

/// In the order of `/v4/info`.
pub const NAMES: [&str; 13] = [
    "volume",
    "equalizer",
    "karaoke",
    "timescale",
    "tremolo",
    "vibrato",
    "distortion",
    "rotation",
    "channelMix",
    "lowPass",
    "tone",
    "muffle",
    "reverb",
];

const RATE: f64 = SAMPLE_RATE as f64;
/// Left and right.
type Pair = [f32; 2];
const FRAME_PAIRS: usize = FRAME_LEN / 2;

/// Centre frequencies in Hz. Each band is 2/3 of an octave wide.
const BANDS: [f64; 15] =
    [25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1e3, 1.6e3, 2.5e3, 4e3, 6.3e3, 10e3, 16e3];
const BAND_Q: f64 = 2.145;

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Filters {
    volume: Option<f64>,
    equalizer: Option<Vec<Band>>,
    #[serde(deserialize_with = "unless_empty")]
    karaoke: Option<Karaoke>,
    #[serde(deserialize_with = "unless_empty")]
    timescale: Option<Timescale>,
    #[serde(deserialize_with = "unless_empty")]
    tremolo: Option<Wobble>,
    #[serde(deserialize_with = "unless_empty")]
    vibrato: Option<Wobble>,
    #[serde(deserialize_with = "unless_empty")]
    distortion: Option<Distortion>,
    #[serde(deserialize_with = "unless_empty")]
    rotation: Option<Rotation>,
    #[serde(deserialize_with = "unless_empty")]
    channel_mix: Option<ChannelMix>,
    #[serde(deserialize_with = "unless_empty")]
    low_pass: Option<LowPass>,
    #[serde(deserialize_with = "unless_empty")]
    plugin_filters: Option<Extras>,
}

/// Where Lavalink has clients put filters it doesn't have itself.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Extras {
    #[serde(deserialize_with = "unless_empty")]
    tone: Option<Tone>,
    #[serde(deserialize_with = "unless_empty")]
    muffle: Option<Muffle>,
    #[serde(deserialize_with = "unless_empty")]
    reverb: Option<Reverb>,
}

/// `{}` means the filter isn't set, even though its defaults would be audible.
fn unless_empty<'de, D: Deserializer<'de>, T: DeserializeOwned>(deserializer: D) -> Result<Option<T>, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(None),
        Value::Object(fields) if fields.is_empty() => Ok(None),
        value => serde_json::from_value(value).map(Some).map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct Band {
    band: usize,
    #[serde(default = "one")]
    gain: f64,
}

fn one() -> f64 {
    1.0
}

/// Settings struct with defaults for missing fields.
macro_rules! settings {
    ($name:ident { $($field:ident: $default:expr),* $(,)? }) => {
        #[derive(Debug, Clone, PartialEq, Deserialize)]
        #[serde(rename_all = "camelCase", default)]
        struct $name { $($field: f64),* }
        impl Default for $name {
            fn default() -> $name { $name { $($field: $default),* } }
        }
    };
}

settings!(Karaoke { level: 1.0, mono_level: 1.0, filter_band: 220.0, filter_width: 100.0 });
settings!(Timescale { speed: 1.0, pitch: 1.0, rate: 1.0 });
settings!(Wobble { frequency: 2.0, depth: 0.5 });
settings!(Rotation { rotation_hz: 0.0 });
settings!(LowPass { smoothing: 20.0 });
settings!(ChannelMix { left_to_left: 1.0, left_to_right: 0.0, right_to_left: 0.0, right_to_right: 1.0 });
settings!(Tone { bass: 0.0, treble: 0.0 });
settings!(Muffle { cutoff: 500.0 });
settings!(Reverb { mix: 0.25, seconds: 2.0, damping: 6000.0 });
settings!(Distortion {
    sin_offset: 0.0,
    sin_scale: 1.0,
    cos_offset: 0.0,
    cos_scale: 1.0,
    tan_offset: 0.0,
    tan_scale: 1.0,
    offset: 0.0,
    scale: 1.0,
});

impl Timescale {
    fn bounded(&self) -> [f64; 3] {
        [self.speed, self.pitch, self.rate].map(|factor| factor.clamp(0.25, 4.0))
    }
}

impl Filters {
    /// Ignores fields it doesn't know.
    pub fn parse(value: &Value) -> Result<Filters, String> {
        if !value.is_object() {
            return Err("filters: not an object".to_string());
        }
        let filters = Filters::deserialize(value).map_err(|e| format!("filters: {e}"))?;
        match filters.equalizer.iter().flatten().find(|band| band.band >= BANDS.len()) {
            Some(band) => Err(format!("filters: equalizer band {} is not 0 to 14", band.band)),
            None => Ok(filters),
        }
    }

    /// Playback speed, 1.0 is normal.
    pub fn pace(&self) -> f64 {
        self.timescale.as_ref().map_or(1.0, |timescale| {
            let [speed, _, rate] = timescale.bounded();
            speed * rate
        })
    }
}

type Effect = Box<dyn FnMut(Pair) -> Pair + Send>;

/// The active filters of one track. With a timescale, frames in and frames out don't match up.
pub struct Chain {
    /// Same order as Lavalink, split around the timescale.
    before: Vec<Effect>,
    timescale: Option<Stretcher>,
    after: Vec<Effect>,
    ready: Vec<Pair>,
}

impl Chain {
    pub fn new(filters: &Filters) -> Chain {
        let (mut before, mut after): (Vec<Effect>, Vec<Effect>) = (Vec::new(), Vec::new());
        if let Some(volume) = filters.volume.filter(|volume| *volume != 1.0) {
            let gain = volume.clamp(0.0, 5.0) as f32;
            before.push(Box::new(move |pair| pair.map(|x| x * gain)));
        }
        before.extend(filters.equalizer.as_deref().and_then(equalizer));
        before.extend(filters.karaoke.as_ref().map(karaoke));
        let extras = filters.plugin_filters.clone().unwrap_or_default();
        before.extend(extras.tone.filter(|tone| *tone != Tone::default()).as_ref().map(tone));
        let timescale = filters.timescale.as_ref().map(Timescale::bounded).filter(|factors| *factors != [1.0; 3]);
        after.extend(filters.tremolo.as_ref().filter(|tremolo| tremolo.depth > 0.0).map(tremolo));
        after.extend(filters.vibrato.as_ref().filter(|vibrato| vibrato.depth > 0.0).map(vibrato));
        after.extend(filters.distortion.as_ref().filter(|set| **set != Distortion::default()).map(distortion));
        after.extend(extras.muffle.as_ref().map(muffle));
        after.extend(filters.rotation.as_ref().filter(|rotation| rotation.rotation_hz != 0.0).map(rotation));
        after.extend(filters.channel_mix.as_ref().filter(|mix| **mix != ChannelMix::default()).map(channel_mix));
        after.extend(filters.low_pass.as_ref().filter(|low_pass| low_pass.smoothing > 1.0).map(low_pass));
        // last, so the room itself is neither slowed down nor spun around
        after.extend(extras.reverb.filter(|reverb| reverb.mix > 0.0).as_ref().map(reverb));
        Chain { before, timescale: timescale.map(Stretcher::new), after, ready: Vec::new() }
    }

    pub fn is_idle(&self) -> bool {
        self.before.is_empty() && self.timescale.is_none() && self.after.is_empty()
    }

    pub fn push(&mut self, frame: &Frame) {
        let mut pairs = frame.as_chunks::<2>().0.to_vec();
        for effect in &mut self.before {
            pairs.iter_mut().for_each(|pair| *pair = effect(*pair));
        }
        if let Some(timescale) = &mut self.timescale {
            pairs = timescale.push(&pairs);
        }
        self.give(pairs);
    }

    /// End of the track: flush everything and pad the last frame.
    pub fn finish(&mut self) {
        if let Some(timescale) = &mut self.timescale {
            let rest = timescale.finish();
            self.give(rest);
        }
        self.ready.resize(self.ready.len().next_multiple_of(FRAME_PAIRS), [0.0; 2]);
    }

    fn give(&mut self, mut pairs: Vec<Pair>) {
        for effect in &mut self.after {
            pairs.iter_mut().for_each(|pair| *pair = effect(*pair));
        }
        self.ready.extend(pairs);
    }

    pub fn has_frame(&self) -> bool {
        self.ready.len() >= FRAME_PAIRS
    }

    pub fn is_empty(&self) -> bool {
        self.ready.is_empty()
    }

    pub fn take(&mut self) -> Option<Frame> {
        if !self.has_frame() {
            return None;
        }
        let mut frame = [0.0; FRAME_LEN];
        for (to, from) in frame.as_chunks_mut::<2>().0.iter_mut().zip(self.ready.drain(..FRAME_PAIRS)) {
            *to = from;
        }
        Some(frame)
    }
}

/// One channel. `f64` because the poles at 25 Hz are too close to the edge for `f32`.
#[derive(Clone, Copy)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    held: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], [a0, a1, a2]: [f64; 3]) -> Biquad {
        Biquad { b: b.map(|b| b / a0), a: [a1 / a0, a2 / a0], held: [0.0; 2] }
    }

    /// Band-pass from the Audio EQ Cookbook, unity gain at `hz`.
    fn band(hz: f64, q: f64) -> Biquad {
        let (sin, cos) = (TAU * hz / RATE).sin_cos();
        let alpha = sin / (2.0 * q);
        Biquad::new([alpha, 0.0, -alpha], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
    }

    fn low_pass(hz: f64) -> Biquad {
        let (sin, cos) = (TAU * hz / RATE).sin_cos();
        let alpha = sin / (2.0 * FRAC_1_SQRT_2);
        Biquad::new([(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
    }

    /// Raises everything below `hz`, or above it if `top`, by `gain` dB.
    fn shelf(hz: f64, gain: f64, top: bool) -> Biquad {
        const SLOPE: f64 = 0.8;
        let (sin, cos) = (TAU * hz / RATE).sin_cos();
        // a high shelf is a low one mirrored
        let side = if top { -1.0 } else { 1.0 };
        let (a, cos) = (10f64.powf(gain / 40.0), cos * side);
        let bend = sin * a.sqrt() * ((a + 1.0 / a) * (1.0 / SLOPE - 1.0) + 2.0).sqrt();
        let (up, down) = (a + 1.0, a - 1.0);
        Biquad::new(
            [a * (up - down * cos + bend), side * 2.0 * a * (down - up * cos), a * (up - down * cos - bend)],
            [up + down * cos + bend, side * -2.0 * (down + up * cos), up + down * cos - bend],
        )
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.held[0];
        self.held[0] = self.b[1] * x - self.a[0] * y + self.held[1];
        self.held[1] = self.b[2] * x - self.a[1] * y;
        y
    }

    /// Complex response at `hz`.
    fn response(&self, hz: f64) -> (f64, f64) {
        let at = |c: [f64; 3]| {
            let turn = TAU * hz / RATE;
            let real: f64 = (0..3).map(|n| c[n] * (turn * n as f64).cos()).sum();
            let imaginary: f64 = (0..3).map(|n| -c[n] * (turn * n as f64).sin()).sum();
            (real, imaginary)
        };
        let ((br, bi), (ar, ai)) = (at(self.b), at([1.0, self.a[0], self.a[1]]));
        let size = ar * ar + ai * ai;
        ((br * ar + bi * ai) / size, (bi * ar - br * ai) / size)
    }
}

/// Like lavaplayer, each band is mixed back in at four times its gain: -0.25 removes it, 0.25
/// doubles it.
fn equalizer(bands: &[Band]) -> Option<Effect> {
    let mut gains = [0.0; BANDS.len()];
    for band in bands {
        gains[band.band] = 4.0 * band.gain.clamp(-0.25, 1.0);
    }
    let set = BANDS.iter().zip(gains).filter(|(_, gain)| *gain != 0.0);
    let mut filters: Vec<(f64, [Biquad; 2])> = set.map(|(hz, gain)| (gain, [Biquad::band(*hz, BAND_Q); 2])).collect();
    if filters.is_empty() {
        return None;
    }
    // Take half of the boost (in dB) off the overall level. Leaving it all to the limiter makes
    // everything pump with the kick.
    let loudest = (0..200).map(|step| 20.0 * 1000f64.powf(f64::from(step) / 200.0)).map(|hz| {
        let sum = filters.iter().fold((1.0, 0.0), |(real, imaginary), (gain, [band, _])| {
            let (r, i) = band.response(hz);
            (real + gain * r, imaginary + gain * i)
        });
        sum.0.hypot(sum.1)
    });
    let room = loudest.fold(1.0, f64::max).sqrt().recip();
    Some(Box::new(move |mut pair| {
        for (channel, sample) in pair.iter_mut().enumerate() {
            let x = f64::from(*sample);
            let sum: f64 = filters.iter_mut().map(|(gain, bands)| *gain * bands[channel].run(x)).sum();
            *sample = ((x + sum) * room) as f32;
        }
        pair
    }))
}

/// Bass and treble shelves. What a shelf adds is bent softly near full scale: a loud kick gets less
/// of the boost and a little warmth, instead of making the limiter pull the whole track down.
fn tone(set: &Tone) -> Effect {
    const BASS_HZ: f64 = 105.0;
    const TREBLE_HZ: f64 = 6500.0;
    const MOST: f64 = 0.8;
    let (bass, treble) = (set.bass.clamp(-24.0, 15.0), set.treble.clamp(-24.0, 15.0));
    let mut shelves = [[Biquad::shelf(BASS_HZ, bass, false), Biquad::shelf(TREBLE_HZ, treble, true)]; 2];
    let room = 10f64.powf(-0.5 * bass.max(treble).max(0.0) / 20.0);
    Box::new(move |mut pair| {
        for (sample, shelves) in pair.iter_mut().zip(&mut shelves) {
            let x = f64::from(*sample);
            let added: f64 = shelves.iter_mut().map(|shelf| MOST * ((shelf.run(x) - x) / MOST).tanh()).sum();
            *sample = ((x + added) * room) as f32;
        }
        pair
    })
}

/// Heard through a wall: steep low-pass, mostly mono, and a trace of the rest past the door.
fn muffle(set: &Muffle) -> Effect {
    const WIDTH: f64 = 0.35;
    const LEAK: f64 = 0.03;
    let mut wall = [[Biquad::low_pass(set.cutoff.clamp(60.0, 18_000.0)); 2]; 2];
    Box::new(move |[l, r]| {
        let (l, r) = (f64::from(l), f64::from(r));
        let (mid, side) = ((l + r) / 2.0, (l - r) / 2.0 * WIDTH);
        let through = |wall: &mut [Biquad; 2], x: f64| wall.iter_mut().fold(x, |x, filter| filter.run(x)) + x * LEAK;
        let [left, right] = &mut wall;
        [through(left, mid + side) as f32, through(right, mid - side) as f32]
    })
}

/// A delay line that always holds the last `len` values.
struct Delay(Vec<f32>, usize);

impl Delay {
    fn new(len: f64) -> Delay {
        Delay(vec![0.0; (len as usize).max(1)], 0)
    }

    /// The oldest value, replaced by the newest.
    fn swap(&mut self, x: f32) -> f32 {
        let old = std::mem::replace(&mut self.0[self.1], x);
        self.1 = (self.1 + 1) % self.0.len();
        old
    }

    /// `back` samples ago.
    fn at(&self, back: f32) -> f32 {
        let (whole, part) = (back as usize, back.fract());
        let sample = |back: usize| self.0[(self.1 + self.0.len() - back) % self.0.len()];
        sample(whole) + (sample(whole + 1) - sample(whole)) * part
    }

    /// Schroeder all-pass, smears a click into a burst.
    fn smear(&mut self, x: f32, amount: f32) -> f32 {
        let old = self.0[self.1];
        let kept = x - old * amount;
        self.swap(kept);
        old + kept * amount
    }
}

/// Eight delay lines that feed each other. Their lengths drift slowly, or the tail would ring like
/// metal. Shorter reverbs are also smaller rooms.
fn reverb(set: &Reverb) -> Effect {
    /// Samples, all prime so that echoes don't pile up.
    const LINES: [f64; 8] = [1427.0, 1783.0, 1973.0, 2099.0, 2557.0, 2879.0, 3251.0, 3803.0];
    const SMEARS: [(f64, f32); 4] = [(155.0, 0.75), (116.0, 0.75), (413.0, 0.625), (302.0, 0.625)];
    const DRIFT: f32 = 9.0;
    /// Bass in the room only makes mud.
    const FLOOR_HZ: f64 = 110.0;

    let part = |hz: f64| (1.0 - (-TAU * hz / RATE).exp()) as f32;
    let seconds = set.seconds.clamp(0.2, 10.0);
    let size = (seconds / 2.0).clamp(0.35, 1.2);
    let (wet, dry) = (set.mix.clamp(0.0, 1.0) * FRAC_PI_2).sin_cos();
    let (floor, damping) = (part(FLOOR_HZ), part(set.damping.clamp(500.0, 20_000.0)));
    // down 60 dB after `seconds`
    let fades = LINES.map(|line| 10f64.powf(-3.0 * line * size / RATE / seconds) as f32);
    // as loud as what went in
    let kept = fades.iter().map(|fade| fade * fade).sum::<f32>() / 8.0;
    let level = wet as f32 * ((1.0 - kept) * 1.6).sqrt();

    let mut lines = LINES.map(|line| Delay::new(line * size + f64::from(DRIFT) + 2.0));
    let mut smears: [[Delay; 4]; 2] =
        [0.0, 23.0].map(|more| SMEARS.map(|(line, _)| Delay::new((line + more) * size.min(1.0))));
    let mut ahead = [0; 2].map(|_| Delay::new(0.018 * RATE * size));
    let (mut lows, mut dull, mut turn) = ([0.0f32; 2], [0.0f32; 8], 0.0f64);
    Box::new(move |pair| {
        let fed: Pair = std::array::from_fn(|channel| {
            lows[channel] += (pair[channel] - lows[channel]) * floor;
            let x = ahead[channel].swap(pair[channel] - lows[channel]);
            smears[channel].iter_mut().zip(SMEARS).fold(x, |x, (smear, (_, amount))| smear.smear(x, amount))
        });
        turn = (turn + 0.7 / RATE).fract();
        let (sin, cos) = (turn * TAU).sin_cos();
        let drift = [sin, cos, -sin, -cos].map(|x| (x as f32 + 1.0) / 2.0 * DRIFT);
        for (n, line) in lines.iter().enumerate() {
            let heard = line.at((LINES[n] * size) as f32 + drift[n % 4]);
            dull[n] += (heard - dull[n]) * damping;
        }
        let back: [f32; 8] = std::array::from_fn(|n| dull[n] * fades[n]);
        let shared = back.iter().sum::<f32>() / 4.0;
        for (n, line) in lines.iter_mut().enumerate() {
            line.swap(fed[n % 2] + back[n] - shared);
        }
        let ear = |n: usize| (dull[n] - dull[n + 2] + dull[n + 4] - dull[n + 6]) / 2.0;
        std::array::from_fn(|channel| pair[channel] * dry as f32 + ear(channel) * level)
    })
}

/// Takes out what both sides share (vocals) and keeps the bass. Done per frequency, so instruments
/// on the sides stay in stereo and nothing cancels out in mono. 85 ms late.
fn karaoke(set: &Karaoke) -> Effect {
    const SIZE: usize = 4096;
    const HOP: usize = SIZE / 4;
    let (level, mono) = (set.level.clamp(0.0, 1.0), set.mono_level.clamp(0.0, 1.0));
    let width = set.filter_width.max(1.0);
    // how much of the middle goes at each frequency
    let taken: Vec<f32> = (0..=SIZE / 2)
        .map(|bin| {
            let above = ((bin as f64 * RATE / SIZE as f64 - set.filter_band) / width + 0.5).clamp(0.0, 1.0);
            (level * (1.0 - mono * (1.0 - above))) as f32
        })
        .collect();
    let mut planner = RealFftPlanner::<f32>::new();
    let (forward, inverse) = (planner.plan_fft_forward(SIZE), planner.plan_fft_inverse(SIZE));
    let window: Vec<f32> = (0..SIZE).map(|n| (n as f64 / SIZE as f64 * TAU / 2.0).sin() as f32).collect();
    let mut spectra = [0; 2].map(|_| forward.make_output_vec());
    let mut wave = forward.make_input_vec();
    let mut heard = [[0.0f32; 2]; SIZE];
    let mut ready = [[0.0f32; 2]; SIZE];
    let mut at = 0;
    Box::new(move |pair| {
        let out = std::mem::take(&mut ready[at]);
        heard[at] = pair;
        at = (at + 1) % SIZE;
        if at % HOP != 0 {
            return out;
        }
        for (channel, spectrum) in spectra.iter_mut().enumerate() {
            for (n, x) in wave.iter_mut().enumerate() {
                *x = heard[(at + n) % SIZE][channel] * window[n];
            }
            // only fails if the lengths don't match
            let _ = forward.process(&mut wave, spectrum);
        }
        let [left, right] = &mut spectra;
        for ((l, r), taken) in left.iter_mut().zip(right.iter_mut()).zip(&taken) {
            // the largest shared part that leaves the two sides unrelated
            let (sum, apart) = (*l + *r, (*l - *r).norm());
            let middle: Complex<f32> = sum * (0.5 * (1.0 - apart / (sum.norm() + 1e-9)).max(0.0) * taken);
            (*l, *r) = (*l - middle, *r - middle);
        }
        for (channel, spectrum) in spectra.iter_mut().enumerate() {
            let _ = inverse.process(spectrum, &mut wave);
            for (n, x) in wave.iter().enumerate() {
                ready[(at + n) % SIZE][channel] += x * window[n] / (2 * SIZE) as f32;
            }
        }
        out
    })
}

fn sine(hz: f64) -> impl FnMut() -> f64 + Send {
    let (step, mut at) = (hz / RATE, 0.0f64);
    move || {
        let now = (at * TAU).sin();
        at = (at + step).fract();
        now
    }
}

fn tremolo(set: &Wobble) -> Effect {
    let (depth, mut wave) = (set.depth.min(1.0), sine(set.frequency.clamp(0.0, 100.0)));
    Box::new(move |pair| {
        let gain = (1.0 - depth * (0.5 - 0.5 * wave())) as f32;
        pair.map(|x| x * gain)
    })
}

/// Reads the track from a point that wobbles within the last 2 ms.
fn vibrato(set: &Wobble) -> Effect {
    const HELD: usize = 128;
    let most = 0.002 * RATE;
    let (depth, mut wave) = (set.depth.min(1.0), sine(set.frequency.clamp(0.0, 14.0)));
    let (mut held, mut at) = ([[0.0f32; 2]; HELD], 0usize);
    Box::new(move |pair| {
        at = (at + 1) % HELD;
        held[at] = pair;
        let behind = 2.0 + (wave() * depth + 1.0) / 2.0 * most;
        let (whole, part) = (behind as usize, behind.fract() as f32);
        let sample = |back: usize, channel: usize| held[(at + HELD - back) % HELD][channel];
        std::array::from_fn(|channel| {
            // cubic interpolation
            let [a, b, c, d] = std::array::from_fn(|n| sample(whole - 1 + n, channel));
            let (p, q) = ((c - a) / 2.0, (d - b) / 2.0);
            let (u, v) = (3.0 * (c - b) - 2.0 * p - q, 2.0 * (b - c) + p + q);
            ((v * part + u) * part + p) * part + b
        })
    })
}

/// lavadsp's curve. It adds a DC offset that eats headroom, so that's filtered out afterwards.
fn distortion(set: &Distortion) -> Effect {
    let set = set.clone();
    let mut middle = [0.0f64; 2];
    Box::new(move |mut pair| {
        for (sample, middle) in pair.iter_mut().zip(&mut middle) {
            let x = f64::from(*sample);
            let sin = set.sin_offset + (x * set.sin_scale).sin();
            let cos = set.cos_offset + (x * set.cos_scale).cos();
            let tan = set.tan_offset + (x * set.tan_scale).tan();
            let bent = (set.offset + set.scale * sin * cos * tan).clamp(-1.0, 1.0);
            // about 8 Hz
            *middle += (bent - *middle) * 0.001;
            *sample = (bent - *middle) as f32;
        }
        pair
    })
}

/// Circles the head the way ears tell direction: the far ear hears it later, quieter and duller, and
/// it's duller behind you. Bass stays put.
fn rotation(set: &Rotation) -> Effect {
    /// How much each ear hears of the other side, or one half of the song would leave with it.
    const SHARED: f32 = 0.25;
    /// 0.66 ms, once around half a head.
    const HEAD: f32 = 32.0;
    let mut turn = 0.0f64;
    let step = set.rotation_hz.clamp(-100.0, 100.0) / RATE;
    let mut bass = [Biquad::low_pass(140.0); 2];
    let mut held = [0; 2].map(|_| Delay::new(f64::from(HEAD) + 4.0));
    let (mut dull, soft) = ([0.0f32; 2], (1.0 - (-TAU * 1400.0 / RATE).exp()) as f32);
    Box::new(move |pair| {
        let (side, front) = (turn * TAU).sin_cos();
        turn = (turn + step).rem_euclid(1.0);
        std::array::from_fn(|ear| {
            let low = bass[ear].run(f64::from(pair[ear])) as f32;
            held[ear].swap(pair[ear] * (1.0 - SHARED) + pair[1 - ear] * SHARED - low);
            // 1 right next to this ear, 0 on the far side
            let near = 0.5 + 0.5 * if ear == 0 { -side } else { side } as f32;
            let x = held[ear].at(1.0 + (1.0 - near) * HEAD);
            dull[ear] += (x - dull[ear]) * soft;
            let bright = (0.15 + 0.85 * near) * (0.85 + 0.15 * front as f32);
            // both ears together stay as loud
            low + (dull[ear] + (x - dull[ear]) * bright) * (0.15 + 1.7 * near).sqrt()
        })
    })
}

fn channel_mix(set: &ChannelMix) -> Effect {
    let part = |gain: f64| gain.clamp(-1.0, 1.0) as f32;
    let (ll, lr) = (part(set.left_to_left), part(set.left_to_right));
    let (rl, rr) = (part(set.right_to_left), part(set.right_to_right));
    Box::new(move |[l, r]| [l * ll + r * rl, l * lr + r * rr])
}

fn low_pass(set: &LowPass) -> Effect {
    let (part, mut held) = ((1.0 / set.smoothing) as f32, [0.0f32; 2]);
    Box::new(move |pair| {
        for (held, x) in held.iter_mut().zip(pair) {
            *held += (x - *held) * part;
        }
        held
    })
}

/// Speed and pitch. Speed is done by cutting and overlapping, pitch by resampling (which changes
/// speed too). If both change by the same factor, as with nightcore, only the resampler runs.
struct Stretcher {
    cuts: Option<Cuts>,
    resampler: Option<SincFixedOut<f32>>,
    input: [Vec<f32>; 2],
    /// Resampler delay left to drop.
    skip: usize,
    pace: f64,
    taken: u64,
    given: u64,
}

impl Stretcher {
    fn new([speed, pitch, rate]: [f64; 3]) -> Stretcher {
        let window = WindowFunction::BlackmanHarris2;
        let parameters = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: calculate_cutoff(128, window),
            oversampling_factor: 256,
            interpolation: SincInterpolationType::Cubic,
            window,
        };
        let step = pitch * rate;
        // only fails for ratios <= 0, which `bounded` rules out
        let resampler = SincFixedOut::new(1.0 / step, 1.0, parameters, FRAME_PAIRS, 2).ok().filter(|_| step != 1.0);
        Stretcher {
            cuts: (speed != pitch).then(|| Cuts::new(speed / pitch)),
            skip: resampler.as_ref().map_or(0, Resampler::output_delay),
            resampler,
            input: Default::default(),
            pace: speed * rate,
            taken: 0,
            given: 0,
        }
    }

    fn push(&mut self, pairs: &[Pair]) -> Vec<Pair> {
        self.taken += pairs.len() as u64;
        self.run(pairs)
    }

    fn run(&mut self, pairs: &[Pair]) -> Vec<Pair> {
        let cut = self.cuts.as_mut().map(|cuts| cuts.push(pairs));
        let pairs = cut.as_deref().unwrap_or(pairs);
        let mut out = Vec::new();
        let Some(resampler) = &mut self.resampler else {
            self.given += pairs.len() as u64;
            return pairs.to_vec();
        };
        for (channel, input) in self.input.iter_mut().enumerate() {
            input.extend(pairs.iter().map(|pair| pair[channel]));
        }
        loop {
            let need = resampler.input_frames_next();
            if self.input[0].len() < need {
                break;
            }
            let Ok(done) = resampler.process(&[&self.input[0][..need], &self.input[1][..need]], None) else { break };
            self.input.iter_mut().for_each(|channel| drop(channel.drain(..need)));
            let skip = self.skip.min(done[0].len());
            self.skip -= skip;
            out.extend(done[0][skip..].iter().zip(&done[1][skip..]).map(|(left, right)| [*left, *right]));
        }
        self.given += out.len() as u64;
        out
    }

    fn finish(&mut self) -> Vec<Pair> {
        let total = (self.taken as f64 / self.pace) as u64;
        let mut out = Vec::new();
        let before = self.given;
        while self.given < total {
            out.extend(self.run(&[[0.0; 2]; FRAME_PAIRS]));
        }
        out.truncate(total.saturating_sub(before) as usize);
        out
    }
}

/// WSOLA: changes speed but not pitch. Pieces are taken from the track closer together or further
/// apart than they're laid down, each nudged so the waveforms line up.
struct Cuts {
    tempo: f64,
    input: Vec<Pair>,
    /// What the next piece has to line up with.
    tail: Vec<Pair>,
    /// Rounding left over from the last piece.
    owed: f64,
}

/// 70 ms pieces, 12 ms of overlap, and up to 25 ms of nudging (one wave at 40 Hz).
const PIECE: usize = 3360;
const JOIN: usize = 576;
const MOVE: usize = 1200;

impl Cuts {
    fn new(tempo: f64) -> Cuts {
        Cuts { tempo, input: Vec::new(), tail: Vec::new(), owed: 0.0 }
    }

    fn push(&mut self, pairs: &[Pair]) -> Vec<Pair> {
        self.input.extend_from_slice(pairs);
        let mut out = Vec::new();
        let step = self.tempo * (PIECE - JOIN) as f64;
        while self.input.len() >= (MOVE + PIECE).max(step as usize + 1) {
            let at = if self.tail.is_empty() { 0 } else { self.best_join() };
            if self.tail.is_empty() {
                self.tail = self.input[..JOIN].to_vec();
            }
            let piece = &self.input[at..at + PIECE];
            out.extend(self.tail.iter().zip(piece).enumerate().map(|(n, (old, new))| {
                let x = n as f32 / JOIN as f32;
                [old[0] + (new[0] - old[0]) * x, old[1] + (new[1] - old[1]) * x]
            }));
            out.extend_from_slice(&piece[JOIN..PIECE - JOIN]);
            self.tail = piece[PIECE - JOIN..].to_vec();
            self.owed += step;
            self.input.drain(..self.owed as usize);
            self.owed = self.owed.fract();
        }
        out
    }

    /// The offset that fits the previous piece best. Both channels move together, or the stereo image
    /// would wander.
    fn best_join(&self) -> usize {
        let mono = |pairs: &[Pair]| pairs.iter().map(|[l, r]| l + r).collect::<Vec<f32>>();
        let (tail, track) = (mono(&self.tail), mono(&self.input[..MOVE + JOIN]));
        let likeness = |at: usize| {
            // eight lanes so it vectorizes
            let (mut same, mut size) = ([0.0f32; 8], [0.0f32; 8]);
            for (a, b) in tail.as_chunks::<8>().0.iter().zip(track[at..at + JOIN].as_chunks::<8>().0) {
                for n in 0..8 {
                    same[n] += a[n] * b[n];
                    size[n] += b[n] * b[n];
                }
            }
            same.iter().sum::<f32>() / (size.iter().sum::<f32>() + 1e-9).sqrt()
        };
        let best = |places: &mut dyn Iterator<Item = usize>| {
            places.map(|at| (at, likeness(at))).fold((MOVE / 2, f32::MIN), |a, b| if b.1 > a.1 { b } else { a }).0
        };
        // stay off the edges, the fine search needs room on both sides
        let near = best(&mut (4..=MOVE - 4).step_by(4));
        best(&mut (near - 3..=near + 3))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sound(seconds: f64, wave: impl Fn(f64) -> Pair) -> Vec<Frame> {
        let frame = |number: usize| {
            let mut frame = [0.0; FRAME_LEN];
            for (n, pair) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                *pair = wave((number * FRAME_PAIRS + n) as f64 / RATE);
            }
            frame
        };
        (0..(seconds * 50.0) as usize).map(frame).collect()
    }

    fn tone(hz: f64, size: f64) -> impl Fn(f64) -> Pair {
        move |t| [((t * hz * TAU).sin() * size) as f32; 2]
    }

    fn through(filters: Value, sound: &[Frame]) -> Vec<Pair> {
        let mut chain = Chain::new(&Filters::parse(&filters).unwrap());
        let mut out = Vec::new();
        for frame in sound {
            chain.push(frame);
            out.extend(std::iter::from_fn(|| chain.take()));
        }
        chain.finish();
        out.extend(std::iter::from_fn(|| chain.take()));
        assert!(out.iter().flatten().all(|x| x.is_finite()));
        out.iter().flat_map(|frame| frame.as_chunks::<2>().0.to_vec()).collect()
    }

    fn channel(pairs: &[Pair], channel: usize) -> Vec<f64> {
        pairs.iter().map(|pair| f64::from(pair[channel])).collect()
    }

    fn power(x: &[f64]) -> f64 {
        x.iter().map(|x| x * x).sum::<f64>() / x.len() as f64
    }

    /// Amplitude of the sine at `hz`, and everything else as a share of the total power.
    fn sine_in(x: &[f64], hz: f64) -> (f64, f64) {
        // whole periods only
        let length = ((x.len() as f64 * hz / RATE).floor() * RATE / hz).round() as usize;
        let x = &x[..length];
        let sum = |turn: f64| {
            x.iter().enumerate().map(|(n, x)| x * (n as f64 * hz / RATE * TAU + turn).sin()).sum::<f64>() * 2.0
                / x.len() as f64
        };
        let size = sum(0.0).hypot(sum(FRAC_PI_2));
        (size, (1.0 - size * size / 2.0 / power(x)).max(0.0))
    }

    fn middle(x: &[f64]) -> &[f64] {
        &x[x.len() / 4..x.len() * 3 / 4]
    }

    #[test]
    fn what_lavalink_takes_is_taken_and_what_is_not_set_is_not_heard() {
        let idle = |filters: Value| Chain::new(&Filters::parse(&filters).unwrap()).is_idle();
        assert!(idle(json!({})));
        assert!(idle(json!({
            "volume": 1.0, "equalizer": [{"band": 0, "gain": 0.0}], "karaoke": {}, "timescale": {}, "tremolo": null,
            "vibrato": {}, "distortion": {}, "rotation": {}, "channelMix": {}, "lowPass": {}, "pluginFilters": {"x": 1},
        })));
        for one in [
            json!({"volume": 0.5}),
            json!({"equalizer": [{"band": 14, "gain": 0.1}]}),
            json!({"karaoke": {"level": 1}}),
            json!({"timescale": {"rate": 1.1}}),
            json!({"tremolo": {"depth": 0.2}}),
            json!({"vibrato": {"frequency": 4}}),
            json!({"distortion": {"scale": 2}}),
            json!({"rotation": {"rotationHz": 0.2}}),
            json!({"channelMix": {"leftToRight": 0.5}}),
            json!({"lowPass": {"smoothing": 20}}),
            json!({"pluginFilters": {"tone": {"treble": 3}}}),
            json!({"pluginFilters": {"muffle": {"cutoff": 500}}}),
            json!({"pluginFilters": {"reverb": {"mix": 0.3}}}),
        ] {
            assert!(!idle(one.clone()), "{one}");
        }
        for bad in [json!({"equalizer": [{"band": 15}]}), json!({"timescale": {"speed": "fast"}}), json!([1])] {
            assert!(Filters::parse(&bad).is_err(), "{bad}");
        }
        // way out of range, but it shouldn't blow up
        let wild = json!({"timescale": {"speed": 1e300, "pitch": -1}, "volume": -5, "vibrato": {"frequency": 1e9, "depth": 9},
            "tremolo": {"depth": 9}, "distortion": {"tanScale": 1e300}, "karaoke": {"filterWidth": -1e9},
            "rotation": {"rotationHz": 1e300}, "pluginFilters": {"tone": {"bass": 1e9, "treble": -1e9},
            "muffle": {"cutoff": -1}, "reverb": {"mix": 9, "seconds": -4, "damping": 1e300}}});
        through(wild, &sound(0.5, tone(440.0, 0.5)));
    }

    #[test]
    fn a_band_of_the_equalizer_moves_its_own_part_of_the_sound() {
        let size =
            |filters: Value, hz: f64| sine_in(middle(&channel(&through(filters, &sound(2.0, tone(hz, 0.1))), 0)), hz).0;
        let boost = json!({"equalizer": [{"band": 2, "gain": 0.25}]});
        let ratio = size(boost.clone(), 63.0) / size(boost, 4000.0);
        assert!((1.95..=2.05).contains(&ratio), "{ratio}");
        let cut = size(json!({"equalizer": [{"band": 8, "gain": -0.25}]}), 1000.0);
        assert!(cut < 0.001, "{cut}");
    }

    #[test]
    fn a_timescale_gives_the_pitch_and_length_asked_for_and_a_clean_tone() {
        for (speed, pitch, rate) in
            [(1.2, 1.2, 1.0), (0.85, 0.9, 1.0), (1.25, 1.0, 1.0), (0.7, 1.0, 1.0), (1.0, 1.3, 1.0), (1.0, 1.0, 0.8)]
        {
            for hz in [60.0, 1010.0, 6050.0] {
                let set = json!({"timescale": {"speed": speed, "pitch": pitch, "rate": rate}});
                let out = through(set.clone(), &sound(2.0, tone(hz, 0.5)));
                let expected = 2.0 / (speed * rate) * RATE;
                assert!(
                    (out.len() as f64 - expected).abs() <= FRAME_PAIRS as f64,
                    "{set}: {} of {expected}",
                    out.len()
                );
                // in short pieces, since slow phase drift isn't audible
                for piece in middle(&channel(&out, 0)).as_chunks::<9600>().0 {
                    let (size, rest) = sine_in(piece, hz * pitch * rate);
                    assert!((0.45..=0.52).contains(&size), "{set} {hz} Hz: {size}");
                    // -35 dB
                    assert!(rest < 3e-4, "{set} {hz} Hz: {rest} is not the tone");
                }
            }
        }
    }

    #[test]
    fn karaoke_takes_the_voice_and_leaves_the_band_even_on_one_speaker() {
        let set = json!({"karaoke": {"level": 1.0, "monoLevel": 1.0, "filterBand": 220.0, "filterWidth": 100.0}});
        let one_speaker = |pairs: &[Pair]| pairs.iter().map(|[l, r]| f64::from(l + r) / 2.0).collect::<Vec<_>>();
        let voice = through(set.clone(), &sound(2.0, tone(1000.0, 0.5)));
        assert!(sine_in(middle(&channel(&voice, 0)), 1000.0).0 < 0.02);
        let bass = through(set.clone(), &sound(2.0, tone(60.0, 0.5)));
        assert!(sine_in(middle(&channel(&bass, 0)), 60.0).0 > 0.45);
        // a guitar panned hard left
        for hz in [300.0, 1000.0, 5000.0] {
            let left_only = move |t: f64| [((t * hz * TAU).sin() * 0.5) as f32, 0.0];
            let guitar = through(set.clone(), &sound(2.0, left_only));
            let size = sine_in(middle(&one_speaker(&guitar)), hz).0;
            assert!(size > 0.24, "{hz} Hz: {size}");
        }
        // a voice over a guitar in stereo: the guitar is still in stereo, the voice is not there
        let both = |t: f64| {
            let (voice, guitar) = ((t * 1000.0 * TAU).sin() * 0.4, (t * 1500.0 * TAU).sin() * 0.2);
            [(voice + guitar) as f32, (voice - guitar) as f32]
        };
        let out = through(set, &sound(2.0, both));
        let (left, right) = (channel(&out, 0), channel(&out, 1));
        assert!(sine_in(middle(&left), 1000.0).0 < 0.01 && sine_in(middle(&left), 1500.0).0 > 0.19);
        let apart: Vec<f64> = left.iter().zip(&right).map(|(l, r)| l - r).collect();
        assert!(sine_in(middle(&apart), 1500.0).0 > 0.38);
    }

    #[test]
    fn rotation_goes_round_and_leaves_no_ear_empty() {
        let set = json!({"rotation": {"rotationHz": 0.5}});
        let out = through(set.clone(), &sound(4.0, tone(600.0, 0.5)));
        let (left, right) = (channel(&out, 0), channel(&out, 1));
        let sides = left.chunks(4800).zip(right.chunks(4800)).map(|(l, r)| (power(l), power(r)));
        let (mut most, mut least) = (0.0f64, f64::MAX);
        for (l, r) in sides {
            assert!(((l + r) / 0.25 - 1.0).abs() < 0.25, "both together stay as loud: {}", l + r);
            (most, least) = (most.max(l / r), least.min(l / r));
        }
        assert!(most > 7.0 && least < 0.15 && least > 0.005, "{least} to {most}");
        // bass does not move
        let out = through(set, &sound(4.0, tone(45.0, 0.5)));
        for (l, r) in channel(&out, 0).chunks(9600).zip(channel(&out, 1).chunks(9600)) {
            assert!((0.7..1.4).contains(&(power(l) / power(r))), "{}", power(l) / power(r));
        }
    }

    fn loudness(pairs: &[Pair]) -> f64 {
        10.0 * power(&pairs.iter().flatten().map(|x| f64::from(*x)).collect::<Vec<_>>()).log10()
    }

    /// The same noise every time, different in each ear.
    fn noise(seconds: f64) -> Vec<Frame> {
        let mut state = 1u32;
        let mut frames = sound(seconds, |_| [0.0; 2]);
        for x in frames.iter_mut().flatten() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *x = (f64::from(state) / f64::from(u32::MAX) - 0.5) as f32 * 0.4;
        }
        frames
    }

    #[test]
    fn a_bass_boost_lifts_quiet_bass_and_spares_loud_kicks() {
        let set = json!({"pluginFilters": {"tone": {"bass": 9.0}}});
        let gain = |hz: f64, size: f64| {
            let out = channel(&through(set.clone(), &sound(1.0, tone(hz, size))), 0);
            20.0 * (sine_in(middle(&out), hz).0 / size).log10()
        };
        let (rest, quiet, loud) = (gain(3000.0, 0.1), gain(50.0, 0.05), gain(50.0, 0.8));
        assert!((8.0..=9.5).contains(&(quiet - rest)), "{quiet} over {rest}");
        assert!((3.0..=7.0).contains(&(loud - rest)), "{loud} over {rest}");
        // little enough that the limiter doesn't have to turn the whole track down
        let kick = through(set, &sound(1.0, tone(50.0, 0.8)));
        let peak = middle(&channel(&kick, 0)).iter().fold(0.0f64, |peak, x| peak.max(x.abs()));
        assert!(peak < 1.15, "{peak}");
    }

    #[test]
    fn through_the_wall_only_bass_is_left() {
        let size = |hz: f64| {
            let set = json!({"pluginFilters": {"muffle": {"cutoff": 500}}});
            sine_in(middle(&channel(&through(set, &sound(1.0, tone(hz, 0.5))), 0)), hz).0
        };
        assert!(size(80.0) > 0.45 && size(3000.0) < 0.02, "{} {}", size(80.0), size(3000.0));
    }

    #[test]
    fn a_reverb_is_as_loud_as_the_track_and_dies_away_in_time() {
        for seconds in [0.9, 2.6] {
            let wet = json!({"pluginFilters": {"reverb": {"mix": 1.0, "seconds": seconds, "damping": 20000}}});
            let input = noise(4.0);
            let before: Vec<Pair> = input.iter().flat_map(|frame| frame.as_chunks::<2>().0.to_vec()).collect();
            let after = through(wet.clone(), &input);
            let change = loudness(&after[RATE as usize * 3..]) - loudness(&before);
            assert!(change.abs() < 2.5, "{seconds} s: {change} dB");

            // a burst, then silence
            let mut burst = noise(0.5);
            burst.extend(sound(3.5, |_| [0.0; 2]));
            let out = through(wet, &burst);
            let at = |second: f64| loudness(&out[(second * RATE) as usize..][..4800]);
            let fall = (at(0.7) - at(0.7 + seconds / 2.0)) * 2.0;
            assert!((45.0..=80.0).contains(&fall), "{seconds} s: {fall} dB");
            // the two ears hear different echoes
            let tail = &out[(0.6 * RATE) as usize..][..24_000];
            let (l, r) = (channel(tail, 0), channel(tail, 1));
            let same: f64 = l.iter().zip(&r).map(|(l, r)| l * r).sum::<f64>() / l.len() as f64;
            assert!((same / (power(&l) * power(&r)).sqrt()).abs() < 0.3);
        }
    }

    #[test]
    fn the_other_filters_do_what_their_names_say() {
        let steady = sound(2.0, tone(440.0, 0.5));
        let out = channel(&through(json!({"tremolo": {"frequency": 4, "depth": 0.8}}), &steady), 0);
        let levels: Vec<f64> = out.chunks(480).skip(10).map(|x| power(x).sqrt()).collect();
        let (low, high) = levels.iter().fold((f64::MAX, 0.0f64), |(low, high), x| (low.min(*x), high.max(*x)));
        assert!((0.15..=0.3).contains(&(low / high)), "{low} to {high}");

        let out = channel(&through(json!({"vibrato": {"frequency": 5, "depth": 1.0}}), &steady), 0);
        assert!((power(&out) / 0.125 - 1.0).abs() < 0.02, "as loud as it was");
        assert!(sine_in(middle(&out), 440.0).1 > 0.3, "the pitch does not stand still");

        let low_pass = |hz: f64| {
            sine_in(
                middle(&channel(&through(json!({"lowPass": {"smoothing": 20}}), &sound(1.0, tone(hz, 0.5))), 0)),
                hz,
            )
            .0
        };
        assert!(low_pass(50.0) > 0.45 && low_pass(8000.0) < 0.05);

        let out = through(
            json!({"channelMix": {"leftToLeft": 0.5, "leftToRight": 0.5, "rightToLeft": 0.5, "rightToRight": 0.5}}),
            &sound(1.0, |t| [(t * 440.0 * TAU).sin() as f32, 0.0]),
        );
        assert!(out.iter().all(|[l, r]| l == r));

        let out = channel(&through(json!({"distortion": {"sinScale": 2.0, "scale": 1.5}}), &steady), 0);
        assert!((middle(&out).iter().sum::<f64>() / middle(&out).len() as f64).abs() < 0.01, "off its middle");
    }

    /// CPU cost of each filter. `cargo test --release live_filters -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement"]
    fn live_filters_cost() {
        let music = sound(20.0, |t| [((t * 220.0 * TAU).sin() * (t * 3.0).sin() * 0.5) as f32; 2]);
        let bands: Vec<Value> = (0..15).map(|band| json!({"band": band, "gain": 0.1})).collect();
        for set in [
            json!({"equalizer": bands}),
            json!({"karaoke": {"level": 1}}),
            json!({"timescale": {"speed": 1.2, "pitch": 1.2}}),
            json!({"timescale": {"speed": 0.85, "pitch": 0.9}}),
            json!({"timescale": {"speed": 1.2}}),
            json!({"rotation": {"rotationHz": 0.2}}),
            json!({"pluginFilters": {"tone": {"bass": 6}}}),
            json!({"pluginFilters": {"muffle": {"cutoff": 500}}}),
            json!({"pluginFilters": {"reverb": {"mix": 0.3}}}),
        ] {
            let started = std::time::Instant::now();
            through(set.clone(), &music);
            println!(
                "{:.2}% of a core: {}",
                started.elapsed().as_secs_f64() * 5.0,
                &set.to_string()[..40.min(set.to_string().len())]
            );
        }
    }
}
