//! Crossfading and limiting.

use super::{FRAME_LEN, Frame, SAMPLE_RATE};

const BASS_HZ: f32 = 200.0;
/// The part of the fade in which the bass switches over.
const SWAP: (f32, f32) = (0.3, 0.7);

/// Equal-power gains (in, out) at `x`.
pub fn fade_gains(x: f32) -> (f32, f32) {
    let angle = x.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
    (angle.sin(), angle.cos())
}

#[derive(Default, Clone, Copy)]
struct HighPass(f32, f32);

impl HighPass {
    fn run(&mut self, x: f32, [b0, b1, b2, a1, a2]: [f32; 5]) -> f32 {
        let y = b0 * x + self.0;
        self.0 = b1 * x - a1 * y + self.1;
        self.1 = b2 * x - a2 * y;
        y
    }
}

/// Two basslines at once sound muddy, so the bass switches over in the middle of the fade while
/// everything else crosses the whole way.
pub struct BassSwap {
    taps: [f32; 5],
    incoming: [HighPass; 2],
    outgoing: [HighPass; 2],
}

impl Default for BassSwap {
    fn default() -> BassSwap {
        // Butterworth, from the Audio EQ Cookbook
        let (sin, cos) = (std::f32::consts::TAU * BASS_HZ / SAMPLE_RATE as f32).sin_cos();
        let alpha = sin / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let taps = [(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0, -2.0 * cos, 1.0 - alpha];
        BassSwap {
            taps: taps.map(|tap| tap / (1.0 + alpha)),
            incoming: Default::default(),
            outgoing: Default::default(),
        }
    }
}

/// Mix the old track's frame into the new one's, going from `from` to `to`. Without an old frame
/// the new track still fades in.
///
/// Bass is whatever the high-pass leaves out, so the two always add back up to the original.
pub fn crossfade(new: &mut Frame, old: Option<&Frame>, from: f32, to: f32, swap: &mut BassSwap) {
    let step = (to - from) / (FRAME_LEN / 2) as f32;
    for (n, pair) in new.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let x = from + step * n as f32;
        let (gain_in, gain_out) = fade_gains(x);
        let (bass_in, bass_out) = fade_gains((x - SWAP.0) / (SWAP.1 - SWAP.0));
        for (channel, sample) in pair.iter_mut().enumerate() {
            let (incoming, outgoing) = (*sample, old.map_or(0.0, |old| old[n * 2 + channel]));
            let bass_of_incoming = incoming - swap.incoming[channel].run(incoming, swap.taps);
            let bass_of_outgoing = outgoing - swap.outgoing[channel].run(outgoing, swap.taps);
            *sample = incoming * gain_in
                + bass_of_incoming * (bass_in - gain_in)
                + outgoing * gain_out
                + bass_of_outgoing * (bass_out - gain_out);
        }
    }
}

/// Leaves some room for what encoding adds.
const CEILING: f32 = 0.97;
/// Gain is set every 2.5 ms and recovers over about 300 ms. Any faster and it distorts the bass.
const STEP: usize = 240;
const RISE: f32 = 0.0083;

/// Look-ahead limiter.
pub struct Limiter(f32);

impl Default for Limiter {
    fn default() -> Limiter {
        Limiter(1.0)
    }
}

impl Limiter {
    pub fn run(&mut self, frame: &mut Frame) {
        let steps = frame.as_chunks_mut::<STEP>().0;
        let peak = |step: &[f32; STEP]| step.iter().fold(0.0f32, |peak, x| peak.max(x.abs()));
        let mut most = [1.0f32; FRAME_LEN / STEP + 1];
        for (most, step) in most.iter_mut().zip(steps.iter()) {
            *most = (CEILING / peak(step)).min(1.0);
        }
        for (n, step) in steps.iter_mut().enumerate() {
            // be down in time for the next step
            let to = (self.0 + (1.0 - self.0) * RISE).min(most[n]).min(most[n + 1]);
            if self.0 < 1.0 || to < 1.0 {
                let slope = (to - self.0) / (STEP / 2) as f32;
                for (at, pair) in step.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    let gain = self.0 + slope * at as f32;
                    // a peak right at the start of a frame can't be seen coming, so clip it
                    *pair = pair.map(|x| (x * gain).clamp(-CEILING, CEILING));
                }
            }
            self.0 = to;
        }
    }
}

/// Volume change across one frame, so it doesn't click.
pub fn ramp(frame: &mut Frame, from: f32, to: f32) {
    let slope = (to - from) / (FRAME_LEN / 2) as f32;
    for (n, pair) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let gain = from + slope * n as f32;
        *pair = pair.map(|x| x * gain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crossfade_is_equal_power() {
        let (new, old) = ([0.5; FRAME_LEN], [-0.25; FRAME_LEN]);
        let mixed = |x: f32| {
            let mut frame = new;
            crossfade(&mut frame, Some(&old), x, x, &mut BassSwap::default());
            frame[0]
        };
        assert!((mixed(0.0) - -0.25).abs() < 1e-6, "all old at the start");
        assert!((mixed(1.0) - 0.5).abs() < 1e-6, "all new at the end");
        let (gain_in, gain_out) = fade_gains(0.5);
        assert!((gain_in * gain_in + gain_out * gain_out - 1.0).abs() < 1e-6);
        assert!((gain_in - gain_out).abs() < 1e-6, "halfway, both at 0.707");
        let mut frame = new;
        crossfade(&mut frame, None, 0.5, 0.5, &mut BassSwap::default());
        assert!((frame[0] - 0.5 * gain_in).abs() < 1e-6);
    }

    fn sine(hz: f32, number: usize) -> Frame {
        let mut frame = [0.0; FRAME_LEN];
        for (n, pair) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let at = (number * FRAME_LEN / 2 + n) as f32 / crate::audio::SAMPLE_RATE as f32;
            *pair = [0.5 * (at * hz * std::f32::consts::TAU).sin(); 2];
        }
        frame
    }

    fn rms(frame: &Frame) -> f32 {
        (frame.iter().map(|sample| sample * sample).sum::<f32>() / FRAME_LEN as f32).sqrt()
    }

    /// How much of a sine is left at `x`, either as the old track or as the new one.
    fn heard(hz: f32, x: f32, outgoing: bool) -> f32 {
        let (mut swap, mut last) = (BassSwap::default(), 0.0);
        // let the filter settle
        for number in 0..10 {
            let mut frame = if outgoing { [0.0; FRAME_LEN] } else { sine(hz, number) };
            let old = sine(hz, number);
            crossfade(&mut frame, outgoing.then_some(&old), x, x, &mut swap);
            last = rms(&frame);
        }
        last / rms(&sine(hz, 0))
    }

    #[test]
    fn the_bass_changes_hands_in_the_middle_of_the_fade() {
        // early on only the highs have started to cross
        assert!((heard(60.0, 0.3, true) - 1.0).abs() < 0.03, "{}", heard(60.0, 0.3, true));
        assert!(heard(60.0, 0.3, false) < 0.08, "{}", heard(60.0, 0.3, false));
        assert!((heard(5000.0, 0.3, true) - 0.891).abs() < 0.02, "{}", heard(5000.0, 0.3, true));
        assert!((heard(5000.0, 0.3, false) - 0.454).abs() < 0.02, "{}", heard(5000.0, 0.3, false));
        assert!((heard(60.0, 0.5, true) - 0.707).abs() < 0.01);
        assert!((heard(60.0, 0.5, false) - 0.707).abs() < 0.01);
        assert!(heard(60.0, 0.7, true) < 0.08, "{}", heard(60.0, 0.7, true));
        assert!((heard(60.0, 0.7, false) - 1.0).abs() < 0.03, "{}", heard(60.0, 0.7, false));
        assert!((heard(5000.0, 0.7, true) - 0.454).abs() < 0.02);
    }

    #[test]
    fn the_limiter_keeps_a_loud_sound_whole_and_under_full_scale() {
        // as loud as a big bass boost can get
        let mut limiter = Limiter::default();
        let mut heard: Vec<f32> = Vec::new();
        for number in 0..100 {
            let mut frame = sine(60.0, number).map(|x| x * 8.0);
            limiter.run(&mut frame);
            assert!(frame.iter().all(|x| x.abs() <= CEILING));
            heard.extend(frame.iter().step_by(2));
        }
        // hard clipping would put about 20% into harmonics
        let steady = &heard[48_000..];
        let part = |turn: f32| {
            let wave = |n: usize| ((n % 800) as f32 / 800.0 * std::f32::consts::TAU + turn).sin();
            steady.iter().enumerate().map(|(n, x)| x * wave(n)).sum::<f32>() * 2.0 / steady.len() as f32
        };
        let size = part(0.0).hypot(part(std::f32::consts::FRAC_PI_2));
        let power = steady.iter().map(|x| x * x).sum::<f32>() / steady.len() as f32;
        let harmonics = (1.0 - size * size / 2.0 / power).max(0.0).sqrt();
        assert!(size > 0.85 && harmonics < 0.03, "size {size}, harmonics {harmonics}");

        let mut quiet = sine(440.0, 0);
        Limiter::default().run(&mut quiet);
        assert_eq!(quiet, sine(440.0, 0));
    }
}
