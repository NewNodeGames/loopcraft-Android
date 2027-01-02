//! The Additive synth's bank of sine partials.
//!
//! A note is the sum of up to [`MAX_PARTIALS`] sines. A handful of parameters shape their levels
//! rather than a knob each: a spectral tilt (the brightness), the balance of odd and even
//! partials, one resonance at a fixed frequency (the formant) and a stretch of the series away
//! from whole multiples, as the stiffness of a string or a bar does: partial `n` sounds at
//! `n * sqrt(1 + B * n^2)` times the fundamental (Fletcher, "Normal vibration frequencies of a
//! stiff piano string", JASA 36, 1964), retuned here so the first partial stays on the note.
//!
//! Each sine is a rotating phasor (the coupled-form oscillator: two multiplies and adds per
//! sample instead of a sine call), pulled back to unit length every control block. The levels
//! are worked out once per block of [`BLOCK`] samples and ramped in between, so the brightness
//! can follow the envelope without zipper noise. Band-limiting is by construction: a partial at
//! or above half the sample rate gets no level, whatever the note and its bend.
//!
//! The Piano plays the same bank as a struck string ([`Strike`]): stretched as its key's strings
//! are, shaped by its hammer strike point, bass richness and multi-mode soundboard, sounded as a
//! true triple-string acoustic choir in M/S stereo with a subtle strike pitch-drop, higher partials
//! dying faster in the aftersound than the prompt sound, over a half-sine wooden keybed knock and
//! rounded felt transient, all warmed by a short stereo spruce soundboard reflection diffuser.

use std::f32::consts::{PI, TAU};

use loopcraft_dsp::{Noise, Svf, svf_g};
use loopcraft_project::{Plugin, additive as add, piano};

pub(crate) const MAX_PARTIALS: usize = 32;
/// Samples between two updates of the levels (and of the pitch, while a note glides).
const BLOCK: usize = 32;
/// The tilt at no brightness: the level of partial `n` is `n^-TILT`. At full brightness it is flat.
const TILT: f32 = 3.0;
/// The inharmonicity coefficient `B` at full stretch.
const STIFFNESS: f32 = 0.01;
/// The formant's range in Hz, its width in octaves and its gain at full amount.
const FORMANT_HZ: (f32, f32) = (200.0, 5000.0);
const FORMANT_OCTAVES: f32 = 0.5;
const FORMANT_GAIN: f32 = 7.0;
/// The level of a note: its RMS, and the most its partials may add up to.
const LEVEL: f32 = 0.4;
const PIANO_LEVEL: f32 = 0.46;
const PEAK: f32 = 0.9;

/// Length of the Piano's short feedforward soundboard early-reflection buffer (zero feedback),
/// sized for the 11.1 ms right tap at the engine's 384 kHz sample-rate ceiling (`4262.4` samples).
const BODY_LEN: usize = 4264;
/// Parallel spruce body resonator center frequencies (Hz) and damping values.
const BODY_MODES: [(f32, f32); 3] = [(130.0, 0.55), (265.0, 0.60), (590.0, 0.70)];
/// Low-pass cutoff (Hz) softening the soundboard early reflections.
const BODY_LP_HZ: f32 = 2600.0;
/// Share of the wooden body resonator and early reflections blended into each Piano note.
const BODY_DRY: f32 = 0.88;
const BODY_RES_MIX: f32 = 0.12;
const BODY_REFL_MIX: f32 = 0.16;

#[derive(Clone, Copy, Default)]
struct Partial {
    /// Its frequency over the fundamental's, and the logarithm of its number (for the tilt).
    ratio: f32,
    log: f32,
    /// Its level before the tilt: the odd/even balance and the formant; 0 above Nyquist.
    weight: f32,
    /// The phasor (sine, cosine) and the rotation that is one sample of it (cosine, sine).
    phase: (f32, f32),
    turn: (f32, f32),
    /// Second and third unison strings (flat and sharp companions, used by the Piano).
    phase2: (f32, f32),
    turn2: (f32, f32),
    phase3: (f32, f32),
    turn3: (f32, f32),
    /// The Piano's initial amplitude weight (normalized once at note-on) and relative decay rate.
    base: f32,
    prompt_decay: f32,
    after_decay: f32,
    /// The level now and its change per sample.
    level: f32,
    step: f32,
}

/// Compact feedforward soundboard body resonator & stereo early-reflection diffuser.
pub(crate) struct Soundboard {
    buf: [f32; BODY_LEN],
    pos: usize,
    taps_l: [usize; 3],
    taps_r: [usize; 3],
    lp_a: f32,
    lp_l: f32,
    lp_r: f32,
    modes: [Svf; 3],
    mode_g: [f32; 3],
}

impl Default for Soundboard {
    fn default() -> Self {
        Soundboard {
            buf: [0.0; BODY_LEN],
            pos: 0,
            taps_l: [1, 2, 3],
            taps_r: [1, 2, 3],
            lp_a: 0.5,
            lp_l: 0.0,
            lp_r: 0.0,
            modes: [Svf::default(); 3],
            mode_g: [0.0; 3],
        }
    }
}

impl Soundboard {
    pub(crate) fn new(sample_rate: f32) -> Self {
        let tap = |ms: f32| ((ms * 0.001 * sample_rate).round() as usize).clamp(1, BODY_LEN - 1);
        Soundboard {
            buf: [0.0; BODY_LEN],
            pos: 0,
            taps_l: [tap(2.9), tap(6.1), tap(10.3)],
            taps_r: [tap(3.5), tap(7.3), tap(11.1)],
            lp_a: (1.0 - (-TAU * BODY_LP_HZ / sample_rate).exp()).clamp(0.0, 1.0),
            lp_l: 0.0,
            lp_r: 0.0,
            modes: [Svf::default(); 3],
            mode_g: BODY_MODES.map(|(hz, _)| svf_g(hz.clamp(20.0, 0.42 * sample_rate), sample_rate)),
        }
    }

    pub(crate) fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        let mono = 0.5 * (l + r);
        self.buf[self.pos] = mono;
        let read = |t: usize| self.buf[(self.pos + BODY_LEN - t) % BODY_LEN];
        let ref_l = 0.45 * read(self.taps_l[0]) + 0.33 * read(self.taps_l[1]) + 0.22 * read(self.taps_l[2]);
        let ref_r = 0.45 * read(self.taps_r[0]) + 0.33 * read(self.taps_r[1]) + 0.22 * read(self.taps_r[2]);
        self.pos = (self.pos + 1) % BODY_LEN;
        self.lp_l += self.lp_a * (ref_l - self.lp_l);
        self.lp_r += self.lp_a * (ref_r - self.lp_r);
        let mut res = 0.0;
        for ((svf, &g), &(_, k)) in self.modes.iter_mut().zip(&self.mode_g).zip(&BODY_MODES) {
            res += svf.process(mono, g, k).1;
        }
        let body = (res / 3.0).clamp(-1.0, 1.0) * BODY_RES_MIX;
        (l * BODY_DRY + self.lp_l * BODY_REFL_MIX + body, r * BODY_DRY + self.lp_r * BODY_REFL_MIX + body)
    }
}

pub(crate) struct Partials {
    partials: [Partial; MAX_PARTIALS],
    count: usize,
    /// The fundamental's frequency / sample rate, and the pitch bend the partials are tuned for.
    inc: f32,
    bend: f32,
    /// Unison detune ratios for the Piano's flat and sharp companion strings.
    unison_flat: f32,
    unison_sharp: f32,
    /// M/S stereo width of the Piano's unison shimmer (0.0 = mono; 0.12 = subtle acoustic width).
    width: f32,
    /// Samples until the next control block.
    wait: usize,
    brightness: f32,
    env_amount: f32,
    odd_even: f32,
    /// The formant's frequency / sample rate, and its amount.
    formant: f32,
    formant_amount: f32,
    /// Short spruce soundboard resonator and stereo early-reflection diffuser (used by the Piano).
    board: Soundboard,
}

/// What sets the levels of the partials: the Additive's knobs, or what the Piano makes of a note.
struct Shape {
    harmonics: usize,
    brightness: f32,
    env_amount: f32,
    odd_even: f32,
    /// Where the formant sits (0..1 over [`FORMANT_HZ`]) and how far it lifts the partials.
    formant: f32,
    formant_amount: f32,
    /// The inharmonicity coefficient `B`.
    stiffness: f32,
}

impl Partials {
    /// `inc` is the note's frequency / sample rate.
    pub fn new(p: &Plugin, inc: f32, sample_rate: f32) -> Self {
        let shape = Shape {
            harmonics: (p.get(add::HARMONICS).round() as usize).clamp(1, MAX_PARTIALS),
            brightness: p.get(add::BRIGHTNESS),
            env_amount: p.get(add::ENV_AMOUNT),
            odd_even: p.get(add::ODD_EVEN),
            formant: p.get(add::FORMANT),
            formant_amount: p.get(add::FORMANT_AMOUNT),
            stiffness: STIFFNESS * p.get(add::STRETCH).powi(2),
        };
        Partials::shaped(&shape, inc, sample_rate)
    }

    fn shaped(shape: &Shape, inc: f32, sample_rate: f32) -> Self {
        let stiffness = shape.stiffness;
        let partials = std::array::from_fn(|i| {
            let n = (i + 1) as f32;
            Partial { ratio: n * ((1.0 + stiffness * n * n) / (1.0 + stiffness)).sqrt(), log: n.ln(), phase: (0.0, 1.0), ..Partial::default() }
        });
        Partials {
            partials,
            count: shape.harmonics,
            // Keep the unclamped fundamental ratio (Nyquist is enforced in `tune`/`tune_piano`) so
            // notes started above Nyquist stay silent until bent below it and bend to the true pitch.
            inc: if inc.is_finite() { inc.max(0.0) } else { 0.0 },
            // No note is bent to nothing, so the first block tunes the partials.
            bend: 0.0,
            unison_flat: 1.0,
            unison_sharp: 1.0,
            width: 0.0,
            wait: 0,
            brightness: shape.brightness,
            env_amount: shape.env_amount,
            odd_even: shape.odd_even,
            formant: FORMANT_HZ.0 * (FORMANT_HZ.1 / FORMANT_HZ.0).powf(shape.formant) / sample_rate,
            formant_amount: shape.formant_amount,
            board: Soundboard::default(),
        }
    }

    /// Tunes the partials for a pitch ratio of `bend`: their rotation, and what the formant and
    /// Nyquist make of each at its new frequency.
    fn tune(&mut self, bend: f32) {
        self.bend = bend;
        for (i, partial) in self.partials.iter_mut().take(self.count).enumerate() {
            let inc = self.inc * partial.ratio * bend;
            let (sin, cos) = (inc * TAU).sin_cos();
            partial.turn = (cos, sin);
            // Partial 1 is odd. Only what stays under half the sample rate sounds.
            let balance = 1.0 - if i % 2 == 0 { -self.odd_even } else { self.odd_even }.max(0.0);
            let octaves = (inc / self.formant).max(1e-9).log2() / FORMANT_OCTAVES;
            let formant = 1.0 + FORMANT_GAIN * self.formant_amount * (-0.5 * octaves * octaves).exp();
            partial.weight = if inc < 0.5 { balance * formant } else { 0.0 };
        }
    }

    /// Tunes the Piano's primary string to `bend` and asymmetric flat/sharp companion strings.
    fn tune_piano(&mut self, bend: f32) {
        self.bend = bend;
        for partial in self.partials.iter_mut().take(self.count) {
            let inc = self.inc * partial.ratio * bend;
            let (s1, c1) = (inc * TAU).sin_cos();
            let (s2, c2) = (inc * self.unison_flat * TAU).sin_cos();
            let (s3, c3) = (inc * self.unison_sharp * TAU).sin_cos();
            partial.turn = (c1, s1);
            partial.turn2 = (c2, s2);
            partial.turn3 = (c3, s3);
            partial.weight = if inc * self.unison_sharp < 0.5 { 1.0 } else { 0.0 };
        }
    }

    /// Sets where the Piano's partial levels go over the next block, letting higher partials die
    /// away faster than lower ones (and faster in the aftersound than the prompt sound) without
    /// re-normalizing the sustaining tail back up.
    fn shape_piano(&mut self, prompt: f32, after: f32) {
        let p = prompt.clamp(0.0, 1.0);
        let a = after.clamp(0.0, 1.0);
        for partial in self.partials.iter_mut().take(self.count) {
            let fix1 = 1.5 - 0.5 * (partial.phase.0 * partial.phase.0 + partial.phase.1 * partial.phase.1);
            partial.phase = (partial.phase.0 * fix1, partial.phase.1 * fix1);
            let fix2 = 1.5 - 0.5 * (partial.phase2.0 * partial.phase2.0 + partial.phase2.1 * partial.phase2.1);
            partial.phase2 = (partial.phase2.0 * fix2, partial.phase2.1 * fix2);
            let fix3 = 1.5 - 0.5 * (partial.phase3.0 * partial.phase3.0 + partial.phase3.1 * partial.phase3.1);
            partial.phase3 = (partial.phase3.0 * fix3, partial.phase3.1 * fix3);
            if partial.weight == 0.0 {
                partial.level = 0.0;
                partial.step = 0.0;
                continue;
            }
            let env = PROMPT.0 * p.powf(partial.prompt_decay) + (1.0 - PROMPT.0) * a.powf(partial.after_decay);
            let target = partial.base * env;
            partial.step = (target - partial.level) / BLOCK as f32;
        }
    }

    /// The next stereo sample of the Piano's struck triple-string choir.
    pub fn next_piano(&mut self, bend: f32, prompt: f32, after: f32) -> (f32, f32) {
        if self.wait == 0 {
            self.wait = BLOCK;
            if bend != self.bend {
                self.tune_piano(bend);
            }
            self.shape_piano(prompt, after);
        }
        self.wait -= 1;
        let (mut s1, mut s2, mut s3) = (0.0, 0.0, 0.0);
        for partial in self.partials.iter_mut().take(self.count) {
            let ((sin1, cos1), (tc1, ts1)) = (partial.phase, partial.turn);
            let ((sin2, cos2), (tc2, ts2)) = (partial.phase2, partial.turn2);
            let ((sin3, cos3), (tc3, ts3)) = (partial.phase3, partial.turn3);
            s1 += sin1 * partial.level;
            s2 += sin2 * partial.level;
            s3 += sin3 * partial.level;
            partial.level += partial.step;
            partial.phase = (sin1 * tc1 + cos1 * ts1, cos1 * tc1 - sin1 * ts1);
            partial.phase2 = (sin2 * tc2 + cos2 * ts2, cos2 * tc2 - sin2 * ts2);
            partial.phase3 = (sin3 * tc3 + cos3 * ts3, cos3 * tc3 - sin3 * ts3);
        }
        // Asymmetric 3-string mid/side mix: coherent mono attack at t=0, no destructive cancellation,
        // and natural stereo choir shimmer as the strings drift slightly apart.
        let mid = 0.60 * s1 + 0.20 * s2 + 0.20 * s3;
        let side = self.width * (s3 - s2);
        (mid + side, mid - side)
    }

    /// Sets where the levels go over the next block, for an envelope at `env` (0..1).
    fn shape(&mut self, env: f32) {
        let tilt = TILT * (1.0 - (self.brightness - self.env_amount * (1.0 - env)).clamp(0.0, 1.0));
        let partials = self.partials.iter_mut().take(self.count);
        let (mut sum, mut squares) = (0.0, 0.0);
        for partial in partials {
            // `step` holds the level aimed for until the note's gain is known.
            partial.step = partial.weight * (-tilt * partial.log).exp();
            sum += partial.step;
            squares += partial.step * partial.step;
            // Rounding lets a phasor drift off the unit circle: one Newton step brings it back.
            let fix = 1.5 - 0.5 * (partial.phase.0 * partial.phase.0 + partial.phase.1 * partial.phase.1);
            partial.phase = (partial.phase.0 * fix, partial.phase.1 * fix);
        }
        // An even loudness whatever the spectrum, as long as the peak stays under full scale.
        let gain = if sum > 0.0 { (LEVEL / squares.sqrt()).min(PEAK / sum) } else { 0.0 };
        for partial in self.partials.iter_mut().take(self.count) {
            // A partial that just crossed Nyquist is silent at once, not a block later.
            if partial.weight == 0.0 {
                partial.level = 0.0;
            }
            partial.step = (partial.step * gain - partial.level) / BLOCK as f32;
        }
    }

    /// `bend` is the pitch ratio of a glide (1 = the note's own pitch), `env` the note's envelope.
    pub fn next(&mut self, bend: f32, env: f32) -> f32 {
        if self.wait == 0 {
            self.wait = BLOCK;
            if bend != self.bend {
                self.tune(bend);
            }
            self.shape(env);
        }
        self.wait -= 1;
        let mut out = 0.0;
        for partial in self.partials.iter_mut().take(self.count) {
            let ((sin, cos), (turn_cos, turn_sin)) = (partial.phase, partial.turn);
            out += sin * partial.level;
            partial.level += partial.step;
            partial.phase = (sin * turn_cos + cos * turn_sin, cos * turn_cos - sin * turn_sin);
        }
        out
    }
}

/// The Piano's inharmonicity coefficient on middle C; it doubles every octave up (to [`STIFFNESS`]).
const PIANO_STIFFNESS: f32 = 4e-4;
/// Semitones up the keyboard that halve how long a note rings.
const DECAY_HALVES: f32 = 18.0;
/// The two stages of a struck string's ring: the prompt sound (its share of the start, and how many
/// times as fast it dies away) and the long aftersound.
const PROMPT: (f32, f32) = (0.56, 5.5);
/// Smooth attack ramp (seconds) so the struck string and hammer never click on sample 0.
const ATTACK_SECS: f32 = 0.002;
/// How much faster each higher partial decays relative to the fundamental (aftersound warms faster).
const PROMPT_DAMPING: f32 = 0.16;
const AFTER_DAMPING: f32 = 0.24;
const PARTIAL_DAMPING_EXP: f32 = 1.30;
/// Tension pitch-drop decay constant (seconds) on strike.
const PITCH_DROP_SECS: f32 = 0.010;
/// Broad spruce soundboard body modes (center Hz, width in octaves, gain lift).
const SOUNDBOARD_MODES: [(f32, f32, f32); 3] = [(120.0, 0.85, 0.55), (290.0, 0.75, 0.65), (700.0, 0.80, 0.45)];
/// Gentle high-frequency roll-off above this frequency (Hz) to tame brittle sine whistle.
const PIANO_AIR_HZ: f32 = 4500.0;
/// Floor for the hammer strike-point comb filter so bridge coupling still keeps harmonics alive.
const STRIKE_FLOOR: f32 = 0.12;
/// The hammer's knock at full: its share of the note, felt damping, and wooden keybed pulse.
const KNOCK_SHARE: f32 = 0.44;
const KNOCK_DAMPING: f32 = 1.15;
const WOOD_DAMPING: f32 = 0.38;
const WOOD_PULSE_SECS: f32 = 0.0038;
const WOOD_RING_SECS: f32 = 0.012;
/// Below this a ring or a knock is over (-80 dB).
const SILENT: f32 = 1e-4;

/// A Gaussian boost in log-frequency space for soundboard body modeling.
fn body_mode(hz: f32, center_hz: f32, width_oct: f32, gain: f32) -> f32 {
    let oct = (hz / center_hz).max(1e-6).log2() / width_oct;
    gain * (-0.5 * oct * oct).exp()
}

/// What a Piano note adds to its partials: how the string's ring, triple-string choir, pitch drop
/// and hammer die away.
pub(crate) struct Strike {
    /// The normalized level (1.0 -> 0.0) of each stage of the ring, and what one sample leaves of it.
    prompt: (f32, f32),
    after: (f32, f32),
    /// Smooth attack ramp (0.0 -> 1.0) and its step per sample.
    attack: f32,
    attack_step: f32,
    /// Brief sharp pitch-drop on strike (cents remaining) and per-sample decay.
    pitch_drop: (f32, f32),
    /// Felt knock envelope (level, per-sample decay) and fast rise phase (0.0 -> 1.0).
    knock: (f32, f32),
    felt_rise: f32,
    felt_rise_step: f32,
    /// Half-sine wooden hammer pulse phase (0.0 -> 1.0, step) and body ring tail counter.
    wood_phase: f32,
    wood_step: f32,
    wood_ring: (f32, f32),
    /// The hammer's share of the output, and the wooden knock's share within the hammer.
    share: f32,
    wood_weight: f32,
    /// Subtle keybed stereo pan gains (left, right).
    pan: (f32, f32),
    noise: Noise,
    filter: Svf,
    g: f32,
    wood_filter: Svf,
    wood_g: f32,
}

impl Strike {
    /// A Piano note `semis` (MIDI) struck at `vel`: its partials and how it rings. `seed` picks the knock's noise.
    pub fn new(p: &Plugin, semis: f32, vel: f32, sample_rate: f32, seed: u32) -> (Partials, Strike) {
        let touch = if vel.is_finite() { vel.clamp(0.0, 1.0) } else { 1.0 };
        let octaves = (semis - 60.0) / 12.0;
        let soft = p.get(piano::TOUCH) * (1.0 - touch);
        let brightness = (0.3 + 0.6 * p.get(piano::TONE)) * (1.0 - soft);
        let shape = Shape {
            harmonics: MAX_PARTIALS,
            brightness,
            env_amount: 0.0,
            odd_even: 0.0,
            formant: 0.3,
            formant_amount: 0.0,
            stiffness: (PIANO_STIFFNESS * octaves.exp2()).min(STIFFNESS),
        };
        let hz = loopcraft_dsp::note_hz(semis);
        let mut partials = Partials::shaped(&shape, hz / sample_rate, sample_rate);
        partials.board = Soundboard::new(sample_rate);

        // Unison strings: 1 wound string in deep bass, 2 in tenor, asymmetric 3-string choir above.
        let (cents_flat, cents_sharp, width) = if semis < 38.0 {
            (0.0, 0.0, 0.0)
        } else if semis < 55.0 {
            let t = (semis - 38.0) / 17.0;
            (0.0, 0.30 + 0.16 * t, 0.08)
        } else {
            let t = ((semis - 55.0) / 53.0).clamp(0.0, 1.0);
            (0.28 + 0.20 * t, 0.36 + 0.28 * t, 0.12)
        };
        partials.unison_flat = (-cents_flat / 1200.0).exp2();
        partials.unison_sharp = (cents_sharp / 1200.0).exp2();
        partials.width = width;

        // Strike point (~1/7 in bass, ~1/8 in middle, ~1/9 in treble), bass harmonic bloom,
        // multi-mode soundboard, per-partial prompt/after decay, and fixed note-on normalization.
        let strike_pos = 0.145 - 0.035 * ((semis - 30.0) / 60.0).clamp(0.0, 1.0);
        let bass = ((60.0 - semis) / 36.0).clamp(0.0, 1.0);
        let tilt = TILT * (1.0 - brightness.clamp(0.0, 1.0));
        let (mut sum, mut squares, mut all_sum, mut all_squares) = (0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32);
        for (i, partial) in partials.partials.iter_mut().take(partials.count).enumerate() {
            let n = (i + 1) as f32;
            partial.phase2 = (0.0, 1.0);
            partial.phase3 = (0.0, 1.0);
            let damp_pow = (n - 1.0).powf(PARTIAL_DAMPING_EXP);
            partial.prompt_decay = 1.0 + PROMPT_DAMPING * damp_pow;
            partial.after_decay = 1.0 + AFTER_DAMPING * damp_pow;
            let f = hz * partial.ratio;
            let raw_comb = (n * PI * strike_pos).sin();
            let sign = if raw_comb >= 0.0 { 1.0 } else { -1.0 };
            let comb = sign * raw_comb.abs().max(STRIKE_FLOOR);
            let bass_mul = if i == 0 { 1.0 - 0.30 * bass } else { 1.0 + bass * 0.95 * (-((n - 2.5) * (n - 2.5)) / 6.0).exp() };
            let mut body = 1.0;
            for &(center, width, lift) in &SOUNDBOARD_MODES {
                body += body_mode(f, center, width, lift);
            }
            let air = 1.0 / (1.0 + (f / PIANO_AIR_HZ).powi(2));
            let inc = f / sample_rate;
            // Retain spectral weights even above Nyquist so a later downward pitch bend can sound them.
            let raw = comb * bass_mul * body * air * (-tilt * partial.log).exp();
            partial.base = raw;
            if inc * partials.unison_sharp < 0.5 {
                sum += raw.abs();
                squares += raw * raw;
            }
            all_sum += raw.abs();
            all_squares += raw * raw;
        }
        let (norm_sum, norm_squares) = if sum > 0.0 && squares > 0.0 { (sum, squares) } else { (all_sum, all_squares) };
        let gain = if norm_sum > 0.0 && norm_squares > 0.0 { (PIANO_LEVEL / norm_squares.sqrt()).min(PEAK / norm_sum) } else { 0.0 };
        for partial in partials.partials.iter_mut().take(partials.count) {
            partial.base *= gain;
            let inc = hz * partial.ratio / sample_rate;
            partial.level = if inc * partials.unison_sharp < 0.5 { partial.base } else { 0.0 };
        }

        let secs = (p.get(piano::DECAY) * (-12.0 * octaves / DECAY_HALVES).exp2()).clamp(0.05, 60.0);
        let fall = |s: f32| (-5.0 / (s * sample_rate)).exp();
        let knock_secs = (0.0065 * (-0.30 * octaves).exp2()).clamp(0.003, 0.011);
        let felt_base = (620.0 * (0.45 * octaves).exp2()).clamp(380.0, 2600.0);
        let felt_hz = (felt_base * (0.6 + 2.0 * touch)).clamp(20.0, 0.45 * sample_rate);
        let wood_hz = (155.0 * (0.28 * octaves).exp2()).clamp(100.0, 340.0).min(0.45 * sample_rate);
        let drop_cents = (2.5 + 8.5 * touch) * (0.6 + 0.4 * (-0.4 * octaves).exp2()).clamp(0.4, 1.4);
        let key_pan = ((semis - 60.0) / 48.0).clamp(-1.0, 1.0) * 0.22;
        let pan = ((1.0 - key_pan * 0.3).min(1.0), (1.0 + key_pan * 0.3).min(1.0));
        let strike = Strike {
            prompt: (1.0, fall(secs / PROMPT.1)),
            after: (1.0, fall(secs)),
            attack: 0.0,
            attack_step: 1.0 / (ATTACK_SECS * sample_rate).max(1.0),
            pitch_drop: (drop_cents, (-1.0 / (PITCH_DROP_SECS * sample_rate)).exp()),
            knock: (1.0, (-1.0 / (knock_secs * sample_rate)).exp()),
            felt_rise: 0.0,
            felt_rise_step: 1.0 / (0.0012 * sample_rate).max(1.0),
            wood_phase: 0.0,
            wood_step: 1.0 / (WOOD_PULSE_SECS * sample_rate).max(1.0),
            wood_ring: (1.0, (-1.0 / (WOOD_RING_SECS * sample_rate)).exp()),
            share: (KNOCK_SHARE * p.get(piano::HAMMER) * (0.3 + 0.7 * touch)).clamp(0.0, 0.65),
            wood_weight: (0.50 - 0.12 * octaves).clamp(0.15, 0.60),
            pan,
            noise: Noise(seed.wrapping_mul(7919) | 1),
            filter: Svf::default(),
            g: svf_g(felt_hz, sample_rate),
            wood_filter: Svf::default(),
            wood_g: svf_g(wood_hz, sample_rate),
        };
        (partials, strike)
    }

    /// The next stereo sample of the note at a pitch ratio of `bend`; `None` once it has died away.
    pub fn next(&mut self, partials: &mut Partials, bend: f32) -> Option<(f32, f32)> {
        let ring = PROMPT.0 * self.prompt.0 + (1.0 - PROMPT.0) * self.after.0;
        if ring < SILENT && self.knock.0 == 0.0 && self.wood_ring.0 == 0.0 {
            return None;
        }
        let (p_now, a_now) = (self.prompt.0, self.after.0);
        self.prompt.0 = if self.prompt.0 < SILENT { 0.0 } else { self.prompt.0 * self.prompt.1 };
        self.after.0 = if self.after.0 < SILENT { 0.0 } else { self.after.0 * self.after.1 };
        let atk = self.attack;
        self.attack = (self.attack + self.attack_step).min(1.0);

        // Velocity-scaled string-tension pitch drop at strike, snapping cleanly to 0 once negligible.
        let drop_ratio = if self.pitch_drop.0 > 0.01 {
            let r = (self.pitch_drop.0 / 1200.0).exp2().clamp(1.0, 1.02);
            self.pitch_drop.0 *= self.pitch_drop.1;
            r
        } else {
            self.pitch_drop.0 = 0.0;
            1.0
        };

        let mut felt = 0.0;
        if self.knock.0 > 0.0 {
            let white = self.noise.next();
            self.felt_rise = (self.felt_rise + self.felt_rise_step).min(1.0);
            felt = self.filter.process(white, self.g, KNOCK_DAMPING).1.clamp(-1.0, 1.0) * self.knock.0 * self.felt_rise;
            self.knock.0 = if self.knock.0 < SILENT { 0.0 } else { self.knock.0 * self.knock.1 };
        }
        let mut wood = 0.0;
        if self.wood_ring.0 > 0.0 {
            let pulse = if self.wood_phase < 1.0 {
                let v = (self.wood_phase * PI).sin();
                self.wood_phase = (self.wood_phase + self.wood_step).min(1.0);
                v
            } else {
                0.0
            };
            wood = self.wood_filter.process(pulse, self.wood_g, WOOD_DAMPING).1.clamp(-1.0, 1.0);
            self.wood_ring.0 = if self.wood_ring.0 < SILENT { 0.0 } else { self.wood_ring.0 * self.wood_ring.1 };
        }
        let hammer = (felt * (1.0 - self.wood_weight) + wood * self.wood_weight) * atk;
        let (sl, sr) = partials.next_piano(bend * drop_ratio, p_now, a_now);
        let dry_l = (sl * atk * (1.0 - self.share) + hammer * self.share) * self.pan.0;
        let dry_r = (sr * atk * (1.0 - self.share) + hammer * self.share) * self.pan.1;
        let (l, r) = partials.board.process(dry_l, dry_r);
        Some((l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)))
    }
}
