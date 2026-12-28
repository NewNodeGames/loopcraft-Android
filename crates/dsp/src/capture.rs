//! What recording needs beside the take itself: a take at another sample rate, and by how much a
//! sound that was played came back late (the calibration of the round trip).
//!
//! Resampling is band-limited interpolation with a windowed sinc (J. O. Smith, "Digital Audio
//! Resampling Home Page", CCRMA): a Blackman window over [`ZEROS`] zero crossings a side, cut off
//! at the lower of the two Nyquist rates. That is some 70 dB of stop band, with a pass band that
//! starts to fall in the top tenth below Nyquist: better than the linear interpolation a voice
//! plays a sample at another rate with, short of a mastering converter.
//!
//! The delay is the lag of the largest normalised cross-correlation of what was played with what
//! was heard (the matched filter of radar and sonar: Turin, "An Introduction to Matched Filters",
//! IRE Trans. Information Theory 6(3), 1960). The sound played is a sweep, because the correlation
//! of a sweep with itself is one narrow peak, where that of a row of clicks has one per click.

use std::f64::consts::PI;

use crate::AudioBuffer;

/// Zero crossings of the sinc on each side of a resampled frame.
const ZEROS: f64 = 16.0;
/// The most phases the interpolation's taps are tabled for: rates in a simple ratio (44.1 and
/// 48 kHz are 147 to 160) need few; others work each frame's taps out, which is slower.
const MAX_PHASES: u64 = 4096;

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// `buf` at `rate`: the same sound, as long in seconds. As it is when the rate is its own (or no rate).
pub fn resample(buf: &AudioBuffer, rate: u32) -> AudioBuffer {
    if rate == 0 || buf.sample_rate == 0 || rate == buf.sample_rate {
        return buf.clone();
    }
    let frames = (buf.frames() as u64).saturating_mul(u64::from(rate)) / u64::from(buf.sample_rate);
    resample_part(buf, 0, rate, 0..frames)
}

/// The input frames on either side of where an output frame lies that resampling from `from` to `to`
/// reads (none when the rates are the same): see [`resample_part`].
pub fn resample_reach(from: u32, to: u32) -> u64 {
    if from == 0 || to == 0 || from == to {
        return 0;
    }
    // Going down, the sinc is stretched to cut off at the new Nyquist rate.
    (ZEROS / (f64::from(to) / f64::from(from)).min(1.0)).ceil() as u64
}

/// The output frames `frames` of a sound resampled to `rate`, from `buf`, which holds the sound's
/// input frames from `first` on: the very frames [`resample`] makes of the whole sound, so long as
/// `buf` holds every frame of it within [`resample_reach`] of where they lie (frames past the
/// sound's ends are silence). A long sound is resampled so a piece at a time, from anywhere.
pub fn resample_part(buf: &AudioBuffer, first: u64, rate: u32, frames: std::ops::Range<u64>) -> AudioBuffer {
    let input = |c: &Vec<f32>, at: i64| usize::try_from(at - first as i64).ok().and_then(|at| c.get(at)).copied().unwrap_or(0.0);
    if rate == 0 || buf.sample_rate == 0 || rate == buf.sample_rate {
        let channel = |c: &Vec<f32>| frames.clone().map(|n| input(c, n as i64)).collect();
        return AudioBuffer { sample_rate: buf.sample_rate, channels: buf.channels.iter().map(channel).collect() };
    }
    let shared = gcd(buf.sample_rate, rate).max(1);
    // Output frame `n` lies at input frame `n * down / up`.
    let (up, down) = (u64::from(rate / shared), u64::from(buf.sample_rate / shared));
    let cut = (up as f64 / down as f64).min(1.0);
    let half = resample_reach(buf.sample_rate, rate) as i64;
    let tap = |x: f64| {
        let t = x * cut;
        if t.abs() >= ZEROS {
            return 0.0;
        }
        let (sinc, window) = (if t.abs() < 1e-9 { 1.0 } else { (PI * t).sin() / (PI * t) }, PI * t / ZEROS);
        (sinc * (0.42 + 0.5 * window.cos() + 0.08 * (2.0 * window).cos()) * cut) as f32
    };
    // The taps of the input frames from `1 - half` to `half` around a frame `phase / up` past one.
    let row = |phase: u64| (1 - half..=half).map(|k| tap(phase as f64 / up as f64 - k as f64)).collect::<Vec<f32>>();
    let table: Vec<Vec<f32>> = if up <= MAX_PHASES { (0..up).map(row).collect() } else { Vec::new() };
    let channel = |c: &Vec<f32>| {
        let frame = |n: u64| {
            let (at, phase) = (n.saturating_mul(down) / up, n.saturating_mul(down) % up);
            let made;
            let taps = match table.get(phase as usize) {
                Some(taps) => taps,
                None => {
                    made = row(phase);
                    &made
                }
            };
            let from = at as i64 + 1 - half;
            taps.iter().enumerate().map(|(k, tap)| input(c, from + k as i64) * tap).sum()
        };
        frames.clone().map(frame).collect()
    };
    AudioBuffer { sample_rate: rate, channels: buf.channels.iter().map(channel).collect() }
}

/// How long the calibration sweep is, in seconds, and what it sweeps over, in Hz: the middle of
/// the range, which a laptop's speaker and microphone both pass.
pub const SWEEP_SECS: f64 = 0.1;
const SWEEP_HZ: (f64, f64) = (500.0, 4000.0);

/// The calibration sound at `rate`: a rising sweep that fades in and out, the same sound at
/// every rate, so what is played at the output's rate can be looked for at the input's.
pub fn sweep(rate: u32) -> Vec<f32> {
    let frames = (f64::from(rate) * SWEEP_SECS) as usize;
    let (from, to) = SWEEP_HZ;
    let sample = |n: usize| {
        let t = n as f64 / f64::from(rate.max(1));
        let phase = 2.0 * PI * (from * t + (to - from) * t * t / (2.0 * SWEEP_SECS));
        let fade = (PI * t / SWEEP_SECS).sin().powi(2);
        (phase.sin() * fade * 0.5) as f32
    };
    (0..frames).map(sample).collect()
}

/// What is heard is the sound when they agree at least this far (1 is the sound alone, and
/// noise as loud as the sound makes about 0.7): below it nothing was heard.
const HEARD: f64 = 0.2;
/// Quieter than this at its loudest, what was heard is silence.
const SILENCE: f32 = 1e-4;

/// How many frames into `heard` the `sound` begins, looked for up to `max_lag` frames in: where
/// the two agree best. `None` when they agree nowhere (silence, noise, a cable that is not there).
pub fn delay_of(sound: &[f32], heard: &[f32], max_lag: usize) -> Option<usize> {
    if sound.is_empty() || heard.len() < sound.len() || !heard.iter().any(|s| s.abs() > SILENCE) {
        return None;
    }
    let power = |x: &[f32]| x.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
    let own = power(sound);
    // The energy of `heard` under the sound at each lag, from running sums.
    let mut sums = Vec::with_capacity(heard.len() + 1);
    sums.push(0.0);
    sums.extend(heard.iter().scan(0.0, |sum, s| {
        *sum += f64::from(*s).powi(2);
        Some(*sum)
    }));
    let agreement = |lag: usize| {
        let under = heard.get(lag..lag + sound.len())?;
        let energy = sums.get(lag + sound.len())? - sums.get(lag)?;
        let dot: f64 = sound.iter().zip(under).map(|(a, b)| f64::from(*a) * f64::from(*b)).sum();
        // A microphone or a cable may turn the sound over: the size counts, not the sign.
        Some((if energy * own > 0.0 { dot.abs() / (energy * own).sqrt() } else { 0.0 }, lag))
    };
    let best = (0..=max_lag.min(heard.len() - sound.len())).filter_map(agreement).max_by(|a, b| a.0.total_cmp(&b.0))?;
    (best.0 >= HEARD).then_some(best.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Noise;

    const RATE: u32 = 8000;

    /// The sweep `delay` frames into a second of `noise` this loud.
    fn heard(delay: usize, noise: f32) -> Vec<f32> {
        let mut hiss = Noise::default();
        let mut out: Vec<f32> = (0..RATE).map(|_| hiss.next() * noise).collect();
        for (o, s) in out.iter_mut().skip(delay).zip(sweep(RATE)) {
            *o += s;
        }
        out
    }

    #[test]
    fn the_sweep_is_found_where_it_was_delayed_to_clean_and_in_noise_and_nothing_in_none() {
        let sound = sweep(RATE);
        assert!(sound.len() == 800 && sound.iter().all(|s| s.abs() <= 0.5) && sound[0] == 0.0);
        for delay in [0, 1, 37, 1234, 4000] {
            assert_eq!(delay_of(&sound, &heard(delay, 0.0), 4000), Some(delay), "clean");
            // Noise as loud as the sweep's own peak: louder than the sweep on average.
            assert_eq!(delay_of(&sound, &heard(delay, 0.5), 4000), Some(delay), "noisy");
        }
        // Turned over and quiet, as through a microphone.
        let quiet: Vec<f32> = heard(321, 0.0).iter().map(|s| s * -0.01).collect();
        assert_eq!(delay_of(&sound, &quiet, 4000), Some(321));
        // Nothing heard: silence, noise alone, a sound past where it is looked for, too little to look in.
        let noise: Vec<f32> = heard(0, 0.5).iter().zip(heard(0, 0.0)).map(|(both, sweep)| both - sweep).collect();
        for nothing in [vec![0.0; RATE as usize], noise, heard(5000, 0.0), vec![0.5; 10], vec![f32::NAN; RATE as usize]] {
            assert_eq!(delay_of(&sound, &nothing, 4000), None);
        }
        assert_eq!(delay_of(&[], &heard(0, 0.0), 4000), None);
    }

    #[test]
    fn a_resampled_tone_is_the_same_tone_as_long_at_the_other_rate() {
        let tone = |rate: u32, frames: usize| (0..frames).map(|n| (n as f64 * 2.0 * PI * 1000.0 / f64::from(rate)).sin() as f32 * 0.5).collect::<Vec<f32>>();
        // A simple ratio both ways (tabled taps), and one that is not (worked out a frame at a time).
        for (from, to) in [(44100, 48000), (48000, 44100), (96000, 44100), (44100, 44101)] {
            let buf = AudioBuffer { sample_rate: from, channels: vec![tone(from, from as usize / 10); 2] };
            let out = resample(&buf, to);
            assert_eq!((out.sample_rate, out.channels.len(), out.frames()), (to, 2, to as usize / 10), "{from} to {to}");
            // Away from the ends, where the sinc runs out of sound.
            let worst = out.channels[1].iter().zip(tone(to, out.frames())).skip(100).take(out.frames() - 200).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(worst < 2e-3, "{from} to {to}: off by {worst}");
        }
        // Above the new Nyquist rate nothing comes through as something else.
        let high: Vec<f32> = (0..9600).map(|n| (n as f64 * 2.0 * PI * 30000.0 / 96000.0).sin() as f32).collect();
        let down = resample(&AudioBuffer { sample_rate: 96000, channels: vec![high] }, 44100);
        assert!(down.channels[0].iter().skip(100).take(4000).all(|s| s.abs() < 2e-3));
        // Nothing to do, and nothing to do it to.
        let buf = AudioBuffer { sample_rate: 48000, channels: vec![vec![0.25; 7]] };
        assert!(resample(&buf, 48000) == buf && resample(&buf, 0) == buf && resample(&AudioBuffer::default(), 48000) == AudioBuffer::default());
    }

    /// A sound resampled a piece at a time, the pieces starting anywhere (not where an output frame
    /// falls on an input frame), comes out as it does whole, at a simple ratio, an odd one and none.
    #[test]
    fn a_sound_resampled_in_pieces_is_the_sound_resampled_whole() {
        let sound: Vec<f32> = (0..3000).map(|n| (n as f32 * 0.37).sin() * 0.5 + (n % 7) as f32 * 0.05).collect();
        for (from, to) in [(96000, 44100), (44101, 32000), (48000, 48000)] {
            let buf = AudioBuffer { sample_rate: from, channels: vec![sound.clone(); 2] };
            let whole = resample(&buf, to);
            let (reach, mut pieces) = (resample_reach(from, to), vec![Vec::new(); 2]);
            let at = |n: u64| n * u64::from(from) / u64::from(to);
            let mut n = 0;
            while n < whole.frames() as u64 {
                let end = (n + 777).min(whole.frames() as u64);
                let (lo, hi) = (at(n).saturating_sub(reach), (at(end - 1) + reach + 1).min(3000));
                let piece = AudioBuffer { sample_rate: from, channels: vec![sound[lo as usize..hi as usize].to_vec(); 2] };
                for (all, made) in pieces.iter_mut().zip(resample_part(&piece, lo, to, n..end).channels) {
                    all.extend(made);
                }
                n = end;
            }
            assert_eq!(pieces, whole.channels, "{from} to {to}");
        }
    }
}
