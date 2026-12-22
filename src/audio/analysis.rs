//! Loudness, and finding where a track's sound starts and ends, so crossfades land on music and not
//! on silence.

use super::Frame;

pub const QUIET_DB: f32 = -50.0;
/// How far below its loud parts a track counts as over.
const TAIL_DB: f32 = 20.0;

/// Power in dBFS.
pub fn level(frame: &Frame) -> f32 {
    let power = frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
    // `ln` instead of `log10` because glibc 2.43 bumped the `log10f` symbol and older systems don't
    // have it. The 1e-12 keeps silence at -120 dB.
    (power + 1e-12).ln() * (10.0 / std::f32::consts::LN_10)
}

pub fn is_quiet(frame: &Frame) -> bool {
    level(frame) < QUIET_DB
}

/// How many of these frames to play before the track is effectively over, leaving out trailing
/// silence and the tail of a fade-out. `None` if it's all quiet.
pub fn sound_ends(levels: &[f32]) -> Option<usize> {
    let mut sorted = levels.to_vec();
    sorted.sort_by(f32::total_cmp);
    // loud = the level only 10% of frames go above
    let loud = *sorted.get(levels.len() * 9 / 10)?;
    if loud < QUIET_DB {
        return None;
    }
    let over = (loud - TAIL_DB).max(QUIET_DB);
    levels.iter().rposition(|level| *level >= over).map(|last| last + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::FRAME_LEN;

    fn tone(amplitude: f32) -> Frame {
        let mut frame = [0.0; FRAME_LEN];
        for (n, pair) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *pair = [amplitude * (n as f32 * 0.0576).sin(); 2];
        }
        frame
    }

    #[test]
    fn a_frames_level_is_its_power_in_decibels() {
        assert!(level(&[0.0; FRAME_LEN]) < -100.0);
        assert!(level(&[1.0; FRAME_LEN]).abs() < 0.01);
        assert!((level(&[0.1; FRAME_LEN]) - -20.0).abs() < 0.01);
        assert!((level(&tone(1.0)) - -3.01).abs() < 0.1, "a sine at full scale");
        // -63 and -43 dB
        assert!(is_quiet(&tone(0.001)) && !is_quiet(&tone(0.01)));
    }

    #[test]
    fn the_sound_ends_at_the_last_frame_near_the_tracks_own_loudness() {
        let (loud, silent) = (-14.0, -120.0);
        // trailing silence
        let mut levels = vec![loud; 200];
        levels.extend([silent; 150]);
        assert_eq!(sound_ends(&levels), Some(200));
        // the tail of a fade-out
        let fading: Vec<f32> = (0..300).map(|n| loud - (n as f32 - 100.0).max(0.0) * 0.5).collect();
        assert_eq!(sound_ends(&fading), Some(141));
        assert_eq!(sound_ends(&[loud; 50]), Some(50));
        // a quiet track is measured against itself
        let mut quiet = vec![-40.0; 100];
        quiet.extend([-70.0; 100]);
        assert_eq!(sound_ends(&quiet), Some(100));
        assert_eq!(sound_ends(&[silent; 100]), None);
        assert_eq!(sound_ends(&[]), None);
    }
}
