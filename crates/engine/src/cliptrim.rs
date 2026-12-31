//! Moving one edge of a playlist clip: the part that stays plays what it played there.
//!
//! A reversed clip starts as far into its sample as it is long, so one that lost an edge remembers
//! the whole play it is a part of ([`Untrimmed`]), and the trims only move its edges over that.

use loopcraft_audio::{channel_at, song_secs, tempo_after};
use loopcraft_project::{AudioProps, Channel, Clip, ClipSource, MAX_TICK, PPQ, TEMPO_RANGE, Tick, Untrimmed, sampler};

use crate::Session;
use crate::clips::{channel_rate, sampler_pace, start_delay, start_drawn};

impl Session {
    /// `clip` with its start moved to `to`, as near as its source and the `least` ticks it keeps allow.
    pub fn trim_start(&self, clip: &Clip, to: Tick, least: Tick) -> Clip {
        let latest = clip.end().saturating_sub(least);
        if let Some(play) = self.backwards(clip) {
            let start = to.min(latest).max(self.earliest_start(clip, &play));
            let whole = if start > clip.start { self.whole_from_start(clip) } else { clip.untrimmed() };
            return self.simplest(&part(clip, start, clip.end() - start, whole));
        }
        let start = to.max(clip.start.saturating_sub(clip.offset)).min(latest);
        let offset = clip.offset.saturating_add(start).saturating_sub(clip.start);
        Clip { start, len: clip.end() - start, offset, ..clip.clone() }
    }

    /// `clip` with its end moved to `to`, as near as its source and the `least` ticks it keeps allow.
    pub fn trim_end(&self, clip: &Clip, to: Tick, least: Tick) -> Clip {
        let len = to.saturating_sub(clip.start).max(least);
        let Some(play) = self.backwards(clip) else { return Clip { len, ..clip.clone() } };
        let end = clip.start.saturating_add(len).min(self.latest_end(clip, &play));
        let len = end - clip.start;
        let uncovered = self.position(&play, end) + HAIR;
        if end <= clip.end() || play.goes_round() || play.is_silent() || uncovered >= play.lowest {
            return self.simplest(&part(clip, clip.start, len, clip.untrimmed()));
        }
        // It uncovers what its offset left out, and still starts where it did.
        let offset = (uncovered - play.shift).max(0.0).floor();
        let whole = Untrimmed { len: (play.from - play.shift - offset) / play.rate, ..clip.untrimmed() };
        self.simplest(&Clip { offset: offset as Tick, ..part(clip, clip.start, len, whole) })
    }

    /// The reversed `clip` with its sound moved `by` ticks later under it, as far as its sample goes.
    pub fn slide_reversed(&self, clip: &Clip, by: i64) -> Clip {
        let Some(play) = self.backwards(clip) else { return clip.clone() };
        let (whole, by) = (play.whole, by as f64);
        // What a slip before left over of a tick of its sample hides past its end, and is no trim.
        let past = (whole.len - whole.lead - f64::from(clip.len)).max(0.0);
        let (early, spare) = if past * play.rate < 1.0 { (0.0, past) } else { (past, 0.0) };
        // First over what its trims hide of its whole play, then on over the rest of the sample.
        let over = by.clamp(-early, whole.lead.max(0.0));
        let (offset, len) = play.moved_up(clip, spare, (by - over) * play.rate);
        let untrimmed = Some(Untrimmed { lead: whole.lead - over, len }.clamped());
        self.simplest(&Clip { offset, audio: AudioProps { untrimmed, ..clip.audio }, ..clip.clone() })
    }

    /// How far into its sample what `clip` plays of it starts: more than its offset where a reversed
    /// clip was trimmed at its end.
    pub(crate) fn own_offset(&self, clip: &Clip) -> Tick {
        let play = clip.audio.untrimmed.and_then(|_| self.backwards(clip));
        let end = play.map(|play| self.position(&play, clip.end()).min(play.sample) - play.shift);
        end.map_or(clip.offset, |end| (end.round() as Tick).max(clip.offset))
    }

    /// The whole play of the reversed `clip`, starting with the clip where that starts first and plays
    /// the same: a part cut off it then still knows how far up its sample it began.
    pub(crate) fn whole_from_start(&self, clip: &Clip) -> Untrimmed {
        let Some(own) = self.backwards(clip) else { return clip.untrimmed() };
        let whole = own.whole;
        let longer = whole.from_clip();
        let grown = Clip { audio: AudioProps { untrimmed: Some(longer), ..clip.audio }, ..clip.clone() };
        let alike = |play: Backwards| {
            let ends = self.position(&play, clip.end()) - self.position(&own, clip.end());
            own.channel == play.channel && own.ticks_per_sec == play.ticks_per_sec && (own.top - play.top).abs() < NOISE && ends.abs() < NOISE
        };
        let plays_alike = whole.lead < 0.0 && self.backwards(&grown).is_some_and(alike);
        if plays_alike { longer } else { whole }
    }

    /// How many ticks from its start the reversed `clip` plays its sample: it is silent after.
    pub(crate) fn trimmed_heard(&self, clip: &Clip) -> Tick {
        let Some(play) = self.backwards(clip).filter(|play| !play.goes_round()) else { return clip.len };
        if play.is_silent() {
            return 0;
        }
        first_tick(clip.start, clip.end(), |tick| self.position(&play, tick) <= play.lowest + NOISE) - clip.start
    }

    /// The whole play of `clip` when it is reversed; `None` for one that plays forwards.
    fn backwards(&self, clip: &Clip) -> Option<Backwards> {
        let ClipSource::Audio { channel: id } = clip.source else { return None };
        if !clip.audio.reversed {
            return None;
        }
        let whole = clip.untrimmed();
        let start = f64::from(clip.start) - whole.lead;
        // It keeps the tempo and the sampler settings that automation gives where it starts.
        let channel = channel_at(&self.project, id, start)?;
        let tempo = f64::from(tempo_after(&self.project, start.max(0.0)));
        let scale = sampler_pace(&self.project, clip).1 * tempo / f64::from(self.project.tempo.max(1.0));
        let (sample, looped) = self.region(clip, &channel, scale);
        let (rate, shift) = (channel_rate(&channel), start_drawn(&channel.plugin) * sample);
        let lowest = f64::from(clip.offset) + shift;
        let ticks_per_sec = tempo * f64::from(PPQ) / 60.0;
        // It starts with the clip where that comes first, but no further up than its sample's end.
        let begins = start.min(f64::from(clip.start));
        let early = self.secs_between(begins, start) * ticks_per_sec * rate;
        let highest = (lowest + whole.len * rate + early).min(sample);
        let mut play = Backwards {
            whole,
            begins,
            highest,
            from: highest - early,
            top: highest,
            lowest,
            shift,
            sample,
            ceiling: sample,
            looped,
            rate,
            ticks_per_sec,
            delay: start_delay(clip, &channel.plugin),
            channel,
        };
        if whole.lead < 0.0 && play.highest == sample && !play.is_silent() {
            play.whole.len = (play.from - lowest) / rate;
        }
        play.top = self.position(&play, clip.start).clamp(play.from, sample.max(play.from));
        // One that starts below its loop runs away from it, and must not grow into it.
        if let Some(looped) = play.looped.take_if(|looped| play.top <= looped.start + HAIR) {
            play.ceiling = looped.start - HAIR;
        }
        Some(play)
    }

    /// How long the part of the sample is that `channel` plays for `clip`, and its loop in it, in
    /// ticks that `scale` makes those of another tempo.
    fn region(&self, clip: &Clip, channel: &Channel, scale: f64) -> (f64, Option<Loop>) {
        // (How long a missing sample is, nobody knows.)
        let Some(audio) = self.clip_audio(clip) else { return (f64::from(MAX_TICK), None) };
        let plugin = &channel.plugin;
        let ((lo, hi), (a, b)) = sampler::regions(plugin);
        let frames = audio.buf.frames() as f64;
        let ticks = |from: f32, to: f32| f64::from(to - from) * frames / audio.per_tick * scale;
        let (start, end) = if plugin.get(sampler::REVERSE) >= 0.5 { (ticks(b, hi), ticks(a, hi)) } else { (ticks(lo, a), ticks(lo, b)) };
        let mode = plugin.get(sampler::LOOP) as usize;
        let looped = (mode > 0 && f64::from(b - a) * frames >= 2.0).then_some(Loop { start, end, bounces: mode == 2 });
        (ticks(lo, hi), looped)
    }

    /// Where in the sample `play` is at song tick `tick`, as if it had no end and did not loop.
    fn position(&self, play: &Backwards, tick: Tick) -> f64 {
        let before = (-play.begins).max(0.0) / play.ticks_per_sec;
        let gone = self.secs_between(play.begins.max(0.0), f64::from(tick)) + before;
        let gone = if gone > 0.0 { (gone - play.delay).max(0.0) } else { gone };
        play.highest - gone * play.ticks_per_sec * play.rate
    }

    fn secs_between(&self, from: f64, to: f64) -> f64 {
        song_secs(&self.project, to) - song_secs(&self.project, from)
    }

    /// How early the clip can start: with the end of its sample, or anywhere when it is silent. Not
    /// before its whole play did where that would change what follows.
    fn earliest_start(&self, clip: &Clip, play: &Backwards) -> Tick {
        if play.is_silent() {
            return 0;
        }
        let plugin = &play.channel.plugin;
        let highest = match play.looped.filter(|_| !play.starts_past_loop()) {
            // Its delay goes by where it starts.
            _ if play.delay > 0.0 => play.top,
            // It goes back up as far as it came from.
            Some(looped) if looped.bounces || plugin.get(sampler::CROSSFADE) > 0.0 => play.top,
            // From its loop's end on it would go round.
            Some(looped) => play.top.max(looped.end - 1.0),
            None => play.ceiling,
        };
        first_tick(0, clip.start, |tick| self.position(play, tick) <= highest + HAIR)
    }

    /// How late the clip can end: with the start of its sample, unless it goes round there or is silent.
    fn latest_end(&self, clip: &Clip, play: &Backwards) -> Tick {
        let (at_end, lowest) = (self.position(play, clip.end()), play.looped.map_or(play.shift, |looped| looped.start.max(play.shift)));
        let ended = at_end < play.lowest.max(lowest) - HAIR;
        if play.is_silent() || play.goes_round() || play.can_go_round() && !ended {
            return MAX_TICK.max(clip.end());
        }
        if ended {
            return clip.end();
        }
        let most = (at_end - lowest).max(0.0) / play.rate * f64::from(TEMPO_RANGE.1) * f64::from(PPQ) / 60.0 / play.ticks_per_sec;
        first_tick(clip.end(), clip.end().saturating_add(most.ceil() as Tick), |tick| self.position(play, tick) <= lowest + HAIR)
    }

    /// `clip` without its untrimmed play where it plays the same without.
    fn simplest(&self, clip: &Clip) -> Clip {
        let Some(play) = self.backwards(clip) else { return clip.clone() };
        let trimmed = clip.untrimmed() != Untrimmed { lead: 0.0, len: f64::from(clip.len) };
        // (It may start past the end of a missing sample, which only shows once that is back.)
        if trimmed && self.clip_audio(clip).is_none() {
            return clip.clone();
        }
        let ends = self.position(&play, clip.end());
        let offsets = [Some(clip.offset), whole_tick(ends - play.shift).filter(|end| *end > clip.offset)];
        let plain = offsets.into_iter().flatten().map(|offset| Clip { offset, audio: AudioProps { untrimmed: None, ..clip.audio }, ..clip.clone() });
        let alike = |plain: &Clip| self.backwards(plain).is_some_and(|own| self.plays_alike(clip, &play, &own));
        plain.into_iter().find(alike).unwrap_or_else(|| clip.clone())
    }

    /// Whether `own`, a play that starts with `clip`, sounds as `play` does from there to the clip's end.
    fn plays_alike(&self, clip: &Clip, play: &Backwards, own: &Backwards) -> bool {
        let (now, ends) = (self.position(play, clip.start), self.position(play, clip.end()));
        // (A delay or a loop goes by where it starts, and so does how far that can grow back.)
        let starts_alike = play.whole.lead == own.whole.lead || play.delay == 0.0 && own.delay == 0.0 && play.looped.is_none();
        let set_alike = own.channel == play.channel && (own.sample, own.ticks_per_sec) == (play.sample, play.ticks_per_sec);
        if !set_alike || !starts_alike {
            return false;
        }
        if play.is_silent() || own.is_silent() {
            return play.is_silent() && own.is_silent();
        }
        // Past its loop's start it plays the whole loop, or as far up as it began.
        let rounds_alike = play.looped.is_none_or(|looped| ends >= looped.start || (now - play.top).abs() < NOISE || play.loops_whole() && own.loops_whole());
        (own.top - now).abs() < NOISE && rounds_alike
    }
}

/// `clip` from `start` on, `len` ticks long, as a part of `whole`.
fn part(clip: &Clip, start: Tick, len: Tick, whole: Untrimmed) -> Clip {
    let lead = whole.lead + f64::from(start) - f64::from(clip.start);
    Clip { start, len, audio: AudioProps { untrimmed: Some(Untrimmed { lead, ..whole }.clamped()), ..clip.audio }, ..clip.clone() }
}

fn whole_tick(ticks: f64) -> Option<Tick> {
    (ticks > -NOISE && (ticks - ticks.round()).abs() < NOISE).then(|| ticks.round() as Tick)
}

/// The first tick from `low` on, but no later than `high`, from which on `holds` does.
fn first_tick(mut low: Tick, mut high: Tick, holds: impl Fn(Tick) -> bool) -> Tick {
    while low < high {
        let middle = low + (high - low) / 2;
        if holds(middle) { high = middle } else { low = middle + 1 }
    }
    low
}

/// Rounding noise of a place in a sample, in ticks.
const NOISE: f64 = 1e-6;
/// What is too little of a tick to make a clip a tick longer for.
const HAIR: f64 = 0.01;

/// A sampler's loop, in ticks of its sample.
#[derive(Clone, Copy, PartialEq)]
struct Loop {
    start: f64,
    end: f64,
    bounces: bool,
}

/// The whole play of a reversed clip: from `from` in the sample back to `lowest`; and the clip's own
/// from `top`, which is higher where it starts first.
struct Backwards {
    /// As the clip has it, but no longer than its sample where the clip starts first.
    whole: Untrimmed,
    /// The song tick it starts at, or the clip where that starts first.
    begins: f64,
    /// Places in the sample, in ticks of the tempo it plays at. (`highest` is where it is at `begins`.)
    highest: f64,
    from: f64,
    top: f64,
    lowest: f64,
    /// How far above the clip's offset that is: where the sampler starts at random.
    shift: f64,
    /// The length of the whole sample.
    sample: f64,
    /// How far up it can start and still play what follows the same.
    ceiling: f64,
    /// The loop it comes to.
    looped: Option<Loop>,
    /// The ticks of sample that a tick of that tempo plays.
    rate: f64,
    ticks_per_sec: f64,
    /// The seconds before the sampler starts to play.
    delay: f64,
    /// The channel with the settings it keeps.
    channel: Channel,
}

impl Backwards {
    /// The offset of `clip`, whose whole play this is, and the length of that with both of its ends up
    /// to `by` ticks further up the sample, but for the `spare` song ticks that it plays on too long.
    fn moved_up(&self, clip: &Clip, spare: f64, by: f64) -> (Tick, f64) {
        let low = f64::from(clip.offset) + spare * self.rate;
        // One that outlasts its sample moves down from the end of that, unless it goes round there.
        let outlasts = by < 0.0 && !self.is_silent() && !self.goes_round();
        let most = if outlasts { (self.from - self.shift - low) / self.rate } else { f64::INFINITY };
        // The offset takes whole ticks, and the play goes on for the rest of one.
        let moved = low + by.clamp(-low, (self.sample - self.top).max(0.0));
        let offset = whole_tick(moved).unwrap_or(moved as Tick);
        (offset, (self.whole.len - spare).min(most) + (moved - f64::from(offset)) / self.rate)
    }

    /// Whether the clip starts beyond its sample.
    fn is_silent(&self) -> bool {
        self.lowest >= self.sample
    }

    /// Whether it plays on when it gets to its loop's start: from the loop's end, or back up.
    fn goes_round(&self) -> bool {
        self.can_go_round() && self.looped.is_some_and(|looped| self.lowest <= looped.start)
    }

    /// Whether it would with no offset.
    fn can_go_round(&self) -> bool {
        self.starts_past_loop() || self.looped.is_some_and(|looped| looped.bounces)
    }

    fn loops_whole(&self) -> bool {
        self.starts_past_loop() && self.goes_round()
    }

    fn starts_past_loop(&self) -> bool {
        self.looped.is_some_and(|looped| self.top >= looped.end - NOISE)
    }
}

#[cfg(test)]
mod tests {
    use loopcraft_audio::{PlayMode, render_offline};
    use loopcraft_dsp::AudioBuffer;
    use loopcraft_project::{AutoPoint, AutomationClip, CurveMode, Plugin, PluginKind, Target};
    use serde_json::{Value, json};

    use super::*;

    const RATE: u32 = 9600;
    /// A beat, which lasts a second at the 60 BPM of these songs.
    const BEAT: Tick = 96;
    const BEATS: usize = 4;
    /// The frames of a tick at that tempo.
    const TICK: usize = 100;

    fn run(s: &mut Session, id: &str, p: Value) {
        s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"));
    }

    /// A reversed clip `len` ticks long of a sample of three seconds, each louder than the last.
    fn reversed_clip(len: Tick) -> Session {
        let mut s = Session::default();
        let second = |level: f32| (0..RATE).map(move |i| (i as f32 * 0.3).sin() * level);
        s.add_sample("take.wav", AudioBuffer { sample_rate: RATE, channels: vec![[0.1, 0.2, 0.4].into_iter().flat_map(second).collect()] });
        s.edit().tempo = 60.0;
        let plugin = Plugin { sample: "take.wav".into(), ..Plugin::new(PluginKind::Sampler) };
        let channel = s.edit().add_channel(Channel { plugin, ..Channel::default() }).unwrap();
        run(&mut s, "playlist.addClip", json!({"audio": channel, "track": 0, "start": 0, "len": len}));
        run(&mut s, "playlist.clipProps", json!({"clip": 0, "reversed": true}));
        s
    }

    /// Has the sampler play `frames` of a sound that is nowhere the same twice.
    fn load(s: &mut Session, frames: usize) {
        let sound = |i: usize| (i as f32 * 0.02).sin() * 0.1 + 0.5 * i as f32 / frames as f32;
        s.add_sample("rising.wav", AudioBuffer { sample_rate: RATE, channels: vec![(0..frames).map(sound).collect()] });
        s.edit().channels.last_mut().unwrap().plugin.sample = "rising.wav".into();
    }

    fn played(s: &Session) -> Vec<f32> {
        render_offline(s.project.clone(), s.bank(), RATE, PlayMode::Song, 0.0).channels.swap_remove(0)
    }

    /// How loud each of the first `BEATS` seconds of the song is, away from its edges.
    fn heard(s: &Session) -> [f32; BEATS] {
        let out = played(s);
        let second = RATE as usize;
        std::array::from_fn(|beat| {
            let middle = out.iter().skip(beat * second + second / 10).take(second * 8 / 10);
            middle.fold(0.0_f32, |top, x| top.max(x.abs()))
        })
    }

    fn assert_heard(s: &Session, want: [f32; BEATS]) {
        let heard = heard(s);
        assert!(heard.iter().zip(want).all(|(got, want)| (got - want).abs() < 0.01), "heard {heard:?}, not {want:?}: {:?}", s.project.clips);
    }

    fn trim(s: &mut Session, command: &str, tick: Tick) {
        run(s, command, json!({"tick": tick, "track": 0, "step": BEAT}));
    }

    #[test]
    fn a_reversed_clip_trimmed_at_either_edge_plays_the_rest_where_it_was() {
        let mut s = reversed_clip(3 * BEAT);
        let [third, second, first, _] = heard(&s);
        assert!(third > 1.5 * second && second > 1.5 * first && first > 0.01, "it plays backwards: {:?}", heard(&s));
        trim(&mut s, "playlist.cursorStartLater", 0);
        assert_heard(&s, [0.0, second, first, 0.0]);
        trim(&mut s, "playlist.cursorEndEarlier", BEAT);
        assert_heard(&s, [0.0, second, 0.0, 0.0]);
        // Each edge takes back what it gave up.
        trim(&mut s, "playlist.cursorEndLater", BEAT);
        assert_heard(&s, [0.0, second, first, 0.0]);
        trim(&mut s, "playlist.cursorStartEarlier", BEAT);
        assert_heard(&s, [third, second, first, 0.0]);
    }

    #[test]
    fn a_trimmed_reversed_clip_grows_no_further_than_its_sample() {
        let mut s = reversed_clip(3 * BEAT);
        run(&mut s, "playlist.setClip", json!({"clip": 0, "start": BEAT}));
        let whole = s.project.clips[0].clone();
        // It already starts with the end of its sample.
        trim(&mut s, "playlist.cursorStartEarlier", BEAT);
        assert_eq!(s.project.clips[0], whole);
        // It already ends with its start.
        trim(&mut s, "playlist.cursorEndLater", BEAT);
        assert_eq!(s.project.clips[0], whole);
        // Once it starts further in, its end stops with the start of its sample.
        trim(&mut s, "playlist.cursorStartLater", BEAT);
        let trimmed = s.project.clips[0].clone();
        trim(&mut s, "playlist.cursorEndLater", 2 * BEAT);
        assert_eq!(s.project.clips[0], trimmed);
    }

    #[test]
    fn a_stretched_reversed_clip_that_plays_its_whole_sample_does_not_grow_at_its_start() {
        let mut s = reversed_clip(3 * BEAT);
        // (4/3 is a little less in the clip's 32 bits, so its sample comes out a hair past four beats.)
        run(&mut s, "playlist.clipProps", json!({"clip": 0, "len": 4 * BEAT}));
        run(&mut s, "playlist.setClip", json!({"clip": 0, "start": BEAT}));
        let whole = s.project.clips[0].clone();
        assert!(s.clip_audio(&whole).unwrap().ticks() > f64::from(whole.len), "the case under test");
        trim(&mut s, "playlist.cursorStartEarlier", BEAT);
        assert_eq!(s.project.clips[0], whole);
    }

    /// Trims each edge in turn (as undone in between) and checks that every second left plays as it did.
    fn assert_trims_keep_the_rest(s: &mut Session) {
        let whole = heard(s);
        assert!(whole[0] > 1.5 * whole[2], "it plays backwards: {whole:?}");
        trim(s, "playlist.cursorEndEarlier", 0);
        assert_heard(s, [whole[0], whole[1], whole[2], 0.0]);
        trim(s, "playlist.cursorEndEarlier", 0);
        assert_heard(s, [whole[0], whole[1], 0.0, 0.0]);
        run(s, "edit.step", json!({"steps": -2}));
        trim(s, "playlist.cursorStartLater", 0);
        assert_heard(s, [0.0, whole[1], whole[2], whole[3]]);
    }

    #[test]
    fn a_reversed_clip_of_a_pitched_sampler_plays_the_rest_where_it_was() {
        // A fourth up the clip outlasts its three seconds of sample; a fifth down they outlast the clip.
        for pitch in [5.0, -7.0] {
            let mut s = reversed_clip(4 * BEAT);
            s.edit().channels.last_mut().unwrap().pitch = pitch;
            assert_trims_keep_the_rest(&mut s);
        }
    }

    #[test]
    fn a_reversed_clip_of_a_sampler_an_octave_up_loses_its_silence_first() {
        // The three seconds of sample take one and a half: only silence is left past the second beat.
        let mut s = reversed_clip(3 * BEAT);
        s.edit().channels.last_mut().unwrap().pitch = 12.0;
        let [third, second, ..] = heard(&s);
        trim(&mut s, "playlist.cursorEndEarlier", 0);
        assert_heard(&s, [third, second, 0.0, 0.0]);
        trim(&mut s, "playlist.cursorEndEarlier", 0);
        assert_heard(&s, [third, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn a_reversed_clip_plays_the_rest_where_it_was_under_a_tempo_curve() {
        // Three seconds at the 120 BPM of the curve outlast the clip's two.
        let mut s = reversed_clip(4 * BEAT);
        run(&mut s, "playlist.tempoChange", json!({"tick": 0, "bpm": 120}));
        let points = &mut s.edit().automation[0].points;
        let level = points.iter().map(|point| point.value).fold(0.0, f32::max);
        points.iter_mut().for_each(|point| point.value = level);
        let whole = played(&s);
        trim(&mut s, "playlist.cursorEndEarlier", 0);
        // The clip is a second and a half long now (but for a fade at the cut).
        let kept = RATE as usize * 14 / 10;
        let off = whole.iter().zip(&played(&s)).take(kept).map(|(was, is)| (was - is).abs()).fold(0.0, f32::max);
        assert!(whole[..kept].iter().any(|x| x.abs() > 0.1) && off < 0.01, "it plays something else: {off}");
    }

    /// The most that the song differs from `before` in the given beats, but for the fades at their
    /// edges. (A clip starts on a whole frame: its sound may be one off.)
    fn difference(s: &Session, before: &[f32], beats: std::ops::Range<f64>) -> f32 {
        let frame = |beat: f64| (beat * f64::from(RATE)) as usize;
        let kept = frame(beats.start + 0.02)..frame(beats.end - 0.02);
        let after = played(s);
        assert!(before[kept.clone()].iter().any(|x| x.abs() > 0.05), "it was silent there");
        let off = |by: usize| kept.clone().map(|i| (before[i] - after[i + by - 1]).abs()).fold(0.0, f32::max);
        off(0).min(off(1)).min(off(2))
    }

    #[test]
    fn a_start_trimmed_past_a_tempo_change_leaves_the_rest_where_it_was() {
        for (bpm, seconds) in [(120, 2.0), (40, 4.0)] {
            let mut s = reversed_clip(3 * BEAT);
            run(&mut s, "playlist.tempoChange", json!({"tick": 0, "bpm": 60}));
            run(&mut s, "playlist.tempoChange", json!({"tick": BEAT, "bpm": bpm}));
            // (The tempo jumps there: along a ramp the clip's new offset falls between two ticks.)
            s.edit().automation[0].points.iter_mut().for_each(|point| point.mode = CurveMode::Hold);
            let (whole, before) = (s.project.clips.iter().find(|clip| clip.audio.reversed).unwrap().clone(), played(&s));
            let at = s.project.clips.iter().position(|clip| *clip == whole).unwrap();
            let cut = s.trim_start(&whole, BEAT, BEAT);
            assert_eq!((cut.start, cut.end()), (BEAT, whole.end()));
            s.edit().clips[at] = cut.clone();
            let off = difference(&s, &before, 1.0..seconds);
            assert!(off < 0.02, "at {bpm} BPM it plays something else: {off}, {cut:?}");
            assert_eq!(s.trim_start(&cut, 0, BEAT), whole, "it takes back what it gave up");
        }
    }

    /// Has a curve hold what `target` is at each of the `points` (song tick, its own units) until the next.
    fn automate(s: &mut Session, target: Target, points: &[(Tick, f32)]) {
        let scale = s.project.automation_scale(&target).unwrap();
        let point = |&(tick, units): &(Tick, f32)| AutoPoint { tick, value: scale.level(units), mode: CurveMode::Hold, ..AutoPoint::default() };
        let (index, points) = (s.project.automation.len(), points.iter().map(point).collect());
        s.edit().automation.push(AutomationClip { target, points, ..AutomationClip::default() });
        run(s, "playlist.addClip", json!({"automation": index, "track": 1, "start": 0, "len": 4 * BEAT}));
    }

    #[test]
    fn a_reversed_clip_plays_the_rest_where_it_was_at_the_pitch_a_curve_gives_it() {
        let mut s = reversed_clip(4 * BEAT);
        let channel = s.project.channels.last().unwrap().id;
        automate(&mut s, Target::ChannelPitch { channel }, &[(0, 12.0)]);
        // An octave up, the sample is over after a beat and a half: only silence goes.
        let before = played(&s);
        let cut = s.trim_end(&s.project.clips[0], 2 * BEAT, BEAT);
        assert_eq!(cut.len, 2 * BEAT);
        s.edit().clips[0] = cut;
        assert!(difference(&s, &before, 0.0..1.5) < 0.001);
    }

    #[test]
    fn a_start_trimmed_past_a_pitch_change_keeps_the_pitch_it_had() {
        let mut s = reversed_clip(3 * BEAT);
        let channel = s.project.channels.last().unwrap().id;
        automate(&mut s, Target::ChannelPitch { channel }, &[(0, 0.0), (BEAT / 2, 12.0)]);
        let before = played(&s);
        trim(&mut s, "playlist.cursorStartLater", 0);
        assert_eq!((s.project.clips[0].start, s.project.clips[0].end()), (BEAT, 3 * BEAT));
        assert!(difference(&s, &before, 1.0..3.0) < 0.001);
    }

    /// A reversed clip of a rising sound from beat 1 on, with `params` set in its sampler.
    fn later_clip(len: Tick, params: &[(usize, f32)]) -> Session {
        let mut s = reversed_clip(len);
        load(&mut s, 3 * RATE as usize);
        let sampler = &mut s.edit().channels.last_mut().unwrap().plugin;
        assert!(params.iter().all(|&(param, value)| sampler.set(param, value)));
        run(&mut s, "playlist.setClip", json!({"clip": 0, "start": BEAT}));
        s
    }

    /// Checks that `cut` plays what the clip did in the given beats.
    fn assert_keeps(s: &mut Session, cut: Clip, beats: std::ops::Range<f64>, what: &str) {
        assert_keeps_at(s, 0, cut, beats, what);
    }

    fn assert_keeps_at(s: &mut Session, clip: usize, cut: Clip, beats: std::ops::Range<f64>, what: &str) {
        let before = played(s);
        s.edit().clips[clip] = cut;
        let off = difference(s, &before, beats);
        assert!(off < 0.01, "{what}: {off}, {:?}", s.project.clips[clip]);
    }

    #[test]
    fn a_trimmed_reversed_clip_keeps_every_sampler_setting_it_started_with() {
        let steps = [
            (sampler::ROOT, 60.0, 67.0),
            (sampler::GAIN, -12.0, 0.0),
            (sampler::REVERSE, 0.0, 1.0),
            (sampler::CROSSFADE, 0.0, 300.0),
            // (Only the tempo and the stretch that the project stores count.)
            (sampler::TEMPO, 80.0, 120.0),
            (sampler::STRETCH, 0.0, 1.0),
        ];
        for (param, first, then) in steps {
            for (command, kept) in [("start", 2.5..5.0), ("end", 1.0..2.5)] {
                let mut s = later_clip(4 * BEAT, &[(sampler::LOOP, 1.0), (sampler::TEMPO, 90.0)]);
                let channel = s.project.channels.last().unwrap().id;
                automate(&mut s, Target::ChannelParam { channel, param }, &[(0, first), (2 * BEAT, then)]);
                let (whole, edge) = (s.project.clips[0].clone(), 5 * BEAT / 2);
                let cut = if command == "start" { s.trim_start(&whole, edge, 1) } else { s.trim_end(&whole, edge, 1) };
                assert_keeps(&mut s, cut, kept, &format!("the {command}, parameter {param}"));
            }
        }
    }

    #[test]
    fn a_step_right_at_its_start_comes_too_late_for_a_reversed_clip_trimmed_or_not() {
        let mut s = later_clip(2 * BEAT, &[]);
        let channel = s.project.channels.last().unwrap().id;
        let plain = played(&s);
        automate(&mut s, Target::ChannelPitch { channel }, &[(0, 0.0), (BEAT, 12.0)]);
        assert!(difference(&s, &plain, 1.0..3.0) < 0.001);
        let cut = s.trim_start(&s.project.clips[0], 2 * BEAT, 1);
        assert_keeps(&mut s, cut, 2.0..3.0, "trimmed");
    }

    /// Checks that a clip that starts where the tempo and its pitch step plays on as it did when it is trimmed.
    fn assert_trims_keep_a_clip_at_a_tempo_step(from: f32, to: f32, pitch: f32) {
        for edge in ["start", "end"] {
            let mut s = later_clip(3 * BEAT, &[]);
            let channel = s.project.channels.last().unwrap().id;
            automate(&mut s, Target::Tempo, &[(0, from), (BEAT, to)]);
            automate(&mut s, Target::ChannelPitch { channel }, &[(0, 0.0), (BEAT, pitch)]);
            let whole = s.project.clips[0].clone();
            let cut = if edge == "start" { s.trim_start(&whole, 2 * BEAT, 1) } else { s.trim_end(&whole, 2 * BEAT, 1) };
            let secs = |tick: Tick| song_secs(&s.project, f64::from(tick));
            let kept = secs(cut.start)..secs(cut.end());
            assert_keeps(&mut s, cut, kept, &format!("{from} to {to} BPM, pitch {pitch}, the {edge}"));
        }
    }

    #[test]
    fn a_reversed_clip_that_starts_at_a_tempo_step_plays_the_rest_where_it_was() {
        // The step falls between two frames, or right on one.
        for (from, to) in [(70.0, 70.0), (70.0, 90.0), (130.0, 140.0), (60.0, 90.0)] {
            for pitch in [0.0, -12.0] {
                assert_trims_keep_a_clip_at_a_tempo_step(from, to, pitch);
            }
        }
    }

    #[test]
    fn a_start_grows_no_further_than_leaves_the_rest_as_it_was() {
        let looped = |mode: f32| vec![(sampler::LOOP, mode), (sampler::LOOP_START, 0.2), (sampler::LOOP_END, 0.5)];
        for (params, start) in [(looped(1.0), 49), (looped(2.0), BEAT), (vec![(sampler::ENV_DELAY, 0.25)], BEAT), (vec![], 0)] {
            let mut s = later_clip(BEAT, &params);
            let grown = s.trim_start(&s.project.clips[0], 0, 1);
            assert_eq!((grown.start, grown.end()), (start, 2 * BEAT), "{params:?}");
            assert_keeps(&mut s, grown.clone(), 1.3..2.0, &format!("{params:?}"));
            // What it plays past its old end goes on from there.
            let (short, long) = (s.trim_start(&grown, 3 * BEAT / 2, 1), s.trim_end(&grown, 6 * BEAT, 1));
            let (again, before) = (s.trim_start(&short, 0, 1), played(&s));
            assert_eq!((again.start, again.end()), (grown.start, grown.end()));
            s.edit().clips[0] = again;
            assert_eq!(played(&s), before, "{params:?}, grown again");
            s.edit().clips[0] = long.clone();
            let cut = s.trim_start(&long, 5 * BEAT / 4, 1);
            assert_keeps(&mut s, cut, 1.25..1.4, &format!("{params:?}, longer"));
        }
    }

    #[test]
    fn a_reversed_clip_that_starts_below_its_loop_grows_no_further_than_that() {
        // It plays the first ticks of three beats of sample: up to half a beat below the loop, or right
        // up to it (where the loop's start, a rounded fraction of the sample, may come out just below).
        for (mode, len, loop_start) in [(1.0, BEAT, 144), (2.0, BEAT, 144), (1.0, 69, 69), (2.0, 91, 91)] {
            let what = format!("loop mode {mode} from {loop_start}, {len} ticks");
            let mut s = later_clip(len, &[(sampler::LOOP, mode), (sampler::LOOP_START, loop_start as f32 / 288.0), (sampler::LOOP_END, 0.9)]);
            let grown = s.trim_start(&s.project.clips[0], 0, 1);
            assert_eq!((grown.start, grown.end()), (BEAT + len - loop_start, BEAT + len), "{what}");
            let ends = 1.0 + f64::from(len) / f64::from(BEAT);
            assert_keeps(&mut s, grown.clone(), 1.0..ends, &format!("{what}, grown"));
            let cut = s.trim_start(&grown, 5 * BEAT / 4, 1);
            assert_keeps(&mut s, cut, 1.25..ends, &format!("{what}, cut"));
        }
    }

    #[test]
    fn a_trimmed_reversed_clip_of_a_sampler_that_starts_late_still_ends_late() {
        let mut s = later_clip(2 * BEAT, &[(sampler::ENV_DELAY, 0.25)]);
        let cut = s.trim_start(&s.project.clips[0], 5 * BEAT / 2, 1);
        // A quarter of a beat late, its last sound comes after the clip's end.
        assert_keeps(&mut s, cut, 2.5..3.1, "with a delay");
    }

    #[test]
    fn a_loop_that_a_frame_ends_right_at_is_not_silenced_by_a_trim() {
        let mut s = looping_clip(4 * BEAT, &[]);
        // An octave up, a frame plays 5/3 of the sample's: rounding noise away from its first.
        let sound = (0..15_863).map(|i| 0.5 * i as f32 / 15_863.0).collect();
        s.add_sample("take.wav", AudioBuffer { sample_rate: 8000, channels: vec![sound] });
        s.edit().channels.last_mut().unwrap().pitch = 12.0;
        let cut = s.trim_start(&s.project.clips[0], 5 * BEAT / 2, 1);
        assert_keeps(&mut s, cut, 2.5..4.0, "two rounds in");
    }

    #[test]
    fn a_length_set_for_a_reversed_clip_keeps_what_it_plays_from_its_start() {
        for (length, change) in [(2 * BEAT, -96), (BEAT / 2, -240), (4 * BEAT, 96)] {
            let clip_after = |params: Value| {
                let mut s = reversed_clip(3 * BEAT);
                run(&mut s, "playlist.setClip", params);
                s
            };
            let set = clip_after(json!({"clip": 0, "len": length}));
            let changed = clip_after(json!({"clips": [0], "dlen": change}));
            assert_eq!(set.project.clips[0], changed.project.clips[0], "length {length}");
        }
        let mut s = reversed_clip(3 * BEAT);
        let [third, second, ..] = heard(&s);
        run(&mut s, "playlist.setClip", json!({"clip": 0, "len": 2 * BEAT}));
        assert_heard(&s, [third, second, 0.0, 0.0]);
        // Moved in the same step, it is as long and plays the same from there.
        run(&mut s, "playlist.setClip", json!({"clip": 0, "start": BEAT, "len": BEAT}));
        assert_heard(&s, [0.0, third, 0.0, 0.0]);
    }

    #[test]
    fn a_reversed_clip_takes_a_length_with_an_offset_as_they_are() {
        let mut s = reversed_clip(3 * BEAT);
        run(&mut s, "playlist.setClip", json!({"clip": 0, "len": 100, "offset": 10}));
        let clip = &s.project.clips[0];
        assert_eq!((clip.len, clip.offset, clip.audio.untrimmed), (100, 10, None));
    }

    /// Places a curve that holds the channel's pitch at `pitch` from tick `start` to `end`.
    fn place_pitch(s: &mut Session, pitch: f32, (start, end): (Tick, Tick)) {
        let channel = s.project.channels.last().unwrap().id;
        automate(s, Target::ChannelPitch { channel }, &[(0, pitch)]);
        let placed = s.project.clips.len() - 1;
        run(s, "playlist.setClip", json!({"clip": placed, "start": start, "len": end - start}));
    }

    #[test]
    fn a_curve_placed_where_a_reversed_clip_starts_gives_it_its_settings() {
        // (The curves placed, and the pitch that the clip from beat 1 on plays at.)
        let cases: [(&[(f32, (Tick, Tick))], f32); 4] = [
            (&[(12.0, (BEAT, 4 * BEAT))], 12.0),
            (&[(-5.0, (0, BEAT)), (12.0, (BEAT, 4 * BEAT))], 12.0),
            (&[(12.0, (BEAT, 4 * BEAT)), (-5.0, (0, BEAT))], 12.0),
            (&[(12.0, (0, BEAT))], 0.0),
        ];
        for (curves, pitch) in cases {
            let mut want = later_clip(3 * BEAT, &[]);
            want.edit().channels.last_mut().unwrap().pitch = pitch;
            let mut s = later_clip(3 * BEAT, &[]);
            curves.iter().for_each(|&(level, span)| place_pitch(&mut s, level, span));
            let off = difference(&s, &played(&want), 1.0..2.4);
            assert!(off < 0.01, "{curves:?}: {off}");
            let cut = s.trim_start(&s.project.clips[0], 3 * BEAT / 2, 1);
            assert_keeps(&mut s, cut, 1.5..2.4, "trimmed");
        }
    }

    /// Checks that sliding the clip's sound `by` ticks moves all of it that stays under the clip that far.
    fn assert_slides(s: &mut Session, by: i64, what: &str) {
        let (whole, before) = (s.project.clips[0].clone(), played(s));
        s.edit().clips[0] = s.slide_reversed(&whole, by);
        let (from, to) = (whole.start as usize * TICK, whole.end() as usize * TICK);
        let (slid, by) = (played(s), by as isize * TICK as isize);
        let off = |at: usize| {
            let was = at as isize - by;
            // (Its edges fade.)
            let kept = was > (from + TICK) as isize && was < (to - TICK) as isize;
            if kept { (before.get(was as usize).unwrap_or(&0.0) - slid.get(at).unwrap_or(&0.0)).abs() } else { 0.0 }
        };
        let worst = (from + TICK..to - TICK).map(off).fold(0.0, f32::max);
        assert!(worst < 0.01, "{what} by {by}: off by {worst}, {:?}", s.project.clips);
        s.edit().clips[0] = whole;
    }

    #[test]
    fn a_trimmed_reversed_clip_slides_its_sound_as_far_as_asked() {
        // The whole sample, one it outlasts, an octave up, and one that goes round.
        let cases: [(&str, Tick, &[(usize, f32)]); 4] = [
            ("whole", 3 * BEAT, &[]),
            ("outlasting", 4 * BEAT, &[]),
            ("higher", 3 * BEAT, &[(sampler::PITCH, 12.0)]),
            ("looped", 4 * BEAT, &[(sampler::LOOP, 1.0)]),
        ];
        for (what, len, params) in cases {
            let mut s = reversed_clip(len);
            load(&mut s, 3 * RATE as usize);
            for (param, value) in params {
                s.edit().channels.last_mut().unwrap().plugin.set(*param, *value);
            }
            let trimmed = s.trim_start(&s.project.clips[0], BEAT, 1);
            s.edit().clips[0] = trimmed;
            for by in [1, 7, 48] {
                assert_slides(&mut s, by, what);
            }
            let there = s.slide_reversed(&s.project.clips[0], 60);
            let back = s.slide_reversed(&there, -60);
            assert_eq!(back, s.project.clips[0], "{what}: there and back");
        }
    }

    #[test]
    fn a_reversed_clip_slides_as_far_as_asked_past_what_its_trims_hide() {
        // Trimmed or not, at half, double and an odd speed, by the sampler's pitch or the channel's.
        for (pitch, channel_pitch) in [(-12.0, 0.0), (12.0, 0.0), (0.0, -12.0), (0.0, 5.0)] {
            for trimmed in [true, false] {
                let mut s = reversed_clip(3 * BEAT);
                load(&mut s, 3 * RATE as usize);
                let channel = s.edit().channels.last_mut().unwrap();
                channel.pitch = channel_pitch;
                channel.plugin.set(sampler::PITCH, pitch);
                s.edit().clips[0].len = BEAT;
                s.edit().clips[0].offset = 60;
                if trimmed {
                    let cut = s.trim_start(&s.project.clips[0], BEAT / 2, 1);
                    s.edit().clips[0] = cut;
                }
                for by in [17, 7, 1, -1, -20] {
                    assert_slides(&mut s, by, &format!("pitch {pitch}, the channel's {channel_pitch}, trimmed {trimmed}"));
                }
            }
        }
    }

    #[test]
    fn a_reversed_clip_at_half_speed_slides_its_sound_along_the_song() {
        let mut s = reversed_clip(3 * BEAT);
        load(&mut s, 3 * RATE as usize);
        s.edit().channels.last_mut().unwrap().plugin.set(sampler::PITCH, -12.0);
        trim(&mut s, "playlist.cursorStartLater", 0);
        assert_eq!(s.project.clips[0].audio.untrimmed, None, "the case under test");
        assert_slides(&mut s, 48, "half speed");
    }

    #[test]
    fn slips_of_part_of_a_tick_add_up_and_keep_the_settings_of_a_reversed_clip() {
        // (A pitch at which a tick of the song is no whole tick of the sample.)
        for slips in [&[10, -10][..], &[-10, -5], &[7, 3, -20], &[1; 12], &[-1; 12]] {
            let mut s = later_clip(BEAT, &[(sampler::PITCH, -5.0)]);
            s.edit().clips[0].offset = 60;
            place_pitch(&mut s, 12.0, (BEAT, 4 * BEAT));
            let clip = s.project.clips[0].clone();
            let once = s.slide_reversed(&clip, slips.iter().sum());
            let slid = slips.iter().fold(clip, |clip, by| s.slide_reversed(&clip, *by));
            s.edit().clips[0] = once;
            assert_keeps(&mut s, slid, 1.0..2.0, &format!("{slips:?}"));
        }
    }

    #[test]
    fn a_reversed_clip_that_outlasts_its_sample_slides_its_sound_as_far_as_asked() {
        let mut s = reversed_clip(4 * BEAT);
        load(&mut s, 3 * RATE as usize);
        s.edit().clips[0].offset = BEAT;
        // From the clip's start on it plays two beats up to its offset, and one more once that is lower.
        let before = played(&s);
        let slid = s.slide_reversed(&s.project.clips[0], -48);
        assert_eq!(slid.offset, BEAT / 2);
        s.edit().clips[0] = slid;
        let (after, by) = (played(&s), RATE as usize / 2);
        let kept = TICK..3 * RATE as usize / 2 - TICK;
        let off = kept.map(|at| (before[at + by] - after[at]).abs()).fold(0.0, f32::max);
        assert!(off < 0.01, "off by {off}: {:?}", s.project.clips[0]);
    }

    #[test]
    fn a_reversed_clip_slides_no_further_than_its_sample() {
        let mut s = reversed_clip(3 * BEAT);
        s.edit().clips[0].len = BEAT;
        let slid = |by: i64| s.slide_reversed(&s.project.clips[0], by).offset;
        assert_eq!([-96, 0, 96, 900].map(slid), [0, 0, BEAT, 2 * BEAT]);
    }

    #[test]
    fn a_trimmed_reversed_clip_has_an_offset_of_its_own() {
        let mut s = reversed_clip(3 * BEAT);
        let channel = s.project.channels.last().unwrap().id;
        automate(&mut s, Target::ChannelPitch { channel }, &[(0, 0.0), (BEAT / 2, 12.0)]);
        let whole = s.project.clips[0].clone();
        let middle = s.trim_end(&s.trim_start(&whole, BEAT, 1), 2 * BEAT, 1);
        assert!(middle.audio.untrimmed.is_some() && middle.offset == 0);
        // It plays the middle second of three.
        assert_eq!((s.own_offset(&middle), s.own_offset(&whole)), (BEAT, 0));
    }

    #[test]
    fn a_reversed_clip_plays_the_rest_where_it_was_in_the_region_a_curve_gives_it() {
        let mut s = reversed_clip(4 * BEAT);
        let channel = s.project.channels.last().unwrap().id;
        automate(&mut s, Target::ChannelParam { channel, param: sampler::END }, &[(0, 0.5)]);
        // Half of the sample is over after a beat and a half: only silence goes.
        let before = played(&s);
        let cut = s.trim_end(&s.project.clips[0], 2 * BEAT, BEAT);
        s.edit().clips[0] = cut;
        assert!(difference(&s, &before, 0.0..1.5) < 0.001);
    }

    #[test]
    fn a_reversed_clip_whose_sampler_starts_late_and_at_random_plays_the_rest_where_it_was() {
        let mut s = reversed_clip(3 * BEAT);
        load(&mut s, 3 * RATE as usize);
        let sampler = &mut s.edit().channels.last_mut().unwrap().plugin;
        assert!([(sampler::ENV_DELAY, 0.25), (sampler::RANDOM_START, 0.2), (sampler::DETUNE, 50.0)].iter().all(|&(param, value)| sampler.set(param, value)));
        let (whole, before) = (s.project.clips[0].clone(), played(&s));
        for (cut, kept) in [(s.trim_start(&whole, BEAT, 1), 1.0..1.8), (s.trim_end(&whole, BEAT, 1), 0.3..1.0)] {
            s.edit().clips[0] = cut;
            assert!(difference(&s, &before, kept) < 0.01, "{:?}", s.project.clips[0]);
        }
    }

    #[test]
    fn a_trimmed_reversed_clip_plays_the_same_reopened_or_cut_in_two() {
        let mut s = looping_clip(4 * BEAT, &[]);
        load(&mut s, 3 * RATE as usize);
        trim(&mut s, "playlist.cursorStartLater", 0);
        let before = played(&s);
        let saved = serde_json::to_string(&*s.project).unwrap();
        assert_eq!(serde_json::from_str::<loopcraft_project::Project>(&saved).unwrap().clips, s.project.clips);
        run(&mut s, "playlist.split", json!({"clips": [0], "tick": 2 * BEAT}));
        assert_eq!(s.project.clips.len(), 2);
        // (The first part rings out into the second, as any clip does.)
        for beats in [1.0..2.0, 2.05..4.0] {
            let off = difference(&s, &before, beats.clone());
            assert!(off < 0.001, "{beats:?}: {off}, {:?}", s.project.clips);
        }
    }

    /// The most that the song differs from `before`, but for the fades of a part that ends or starts
    /// at one of the `cuts`. (Its sound may be a frame off: [`difference`].)
    fn changed(s: &Session, before: &[f32], cuts: &[Tick]) -> f32 {
        let after = played(s);
        let near = |i: usize| cuts.iter().any(|cut| i.abs_diff(*cut as usize * TICK) < RATE as usize / 20);
        let at = |i: usize| after.get(i).copied().unwrap_or_default();
        let kept = || (1..before.len() - 1).filter(|i| !near(*i));
        kept().map(|i| (i - 1..=i + 1).map(|j| (before[i] - at(j)).abs()).fold(f32::MAX, f32::min)).fold(0.0, f32::max)
    }

    #[test]
    fn a_trimmed_reversed_clip_cut_anywhere_plays_what_it_played() {
        let samplers: [(&str, f32, &[(usize, f32)]); 7] = [
            ("as it is", 0.0, &[]),
            ("a fifth up", 7.0, &[]),
            ("a fifth down", -7.0, &[]),
            ("looping", 0.0, &[(sampler::LOOP, 1.0), (sampler::LOOP_START, 0.4), (sampler::LOOP_END, 0.6)]),
            ("back and forth", 0.0, &[(sampler::LOOP, 2.0), (sampler::LOOP_START, 0.4), (sampler::LOOP_END, 0.6)]),
            ("detuned, from a random start", 0.0, &[(sampler::DETUNE, 80.0), (sampler::RANDOM_START, 0.3)]),
            ("played backwards", 0.0, &[(sampler::REVERSE, 1.0)]),
        ];
        let mut trimmed = 0;
        for (what, pitch, params) in samplers {
            for edge in ["start", "end", "both"] {
                let mut s = later_clip(4 * BEAT, params);
                s.edit().channels.last_mut().unwrap().pitch = pitch;
                let mut clip = s.project.clips[0].clone();
                if edge != "end" {
                    clip = s.trim_start(&clip, BEAT * 3 / 2, 1);
                }
                if edge != "start" {
                    clip = s.trim_end(&clip, BEAT * 9 / 2, 1);
                }
                // (One that plays the same as a whole clip is one again, and cut as that is.)
                if clip.audio.untrimmed.is_none() {
                    continue;
                }
                trimmed += 1;
                clip.audio.fade_out = BEAT / 4;
                s.edit().clips[0] = clip;
                let before = played(&s);
                assert!(before.iter().any(|x| x.abs() > 0.1), "{what}");
                for at in [BEAT * 3 / 2 + 1, 2 * BEAT + 7, 3 * BEAT, 4 * BEAT] {
                    let edits = [
                        ("playlist.sliceClip", json!({"clip": 0, "tick": at})),
                        ("playlist.insertSpace", json!({"tick": at, "len": BEAT})),
                        ("playlist.copyTime", json!({"start": at, "end": 8 * BEAT})),
                    ];
                    for (command, params) in edits {
                        let clips = s.project.clips.clone();
                        run(&mut s, command, params);
                        if command == "playlist.insertSpace" {
                            assert_eq!(s.project.clips.len(), 2, "{what}, {edge}, at {at}");
                            run(&mut s, "playlist.deleteSpace", json!({"tick": at, "len": BEAT}));
                        } else if command == "playlist.copyTime" {
                            // The part copied takes the place of what it was copied from.
                            run(&mut s, "playlist.deleteSpace", json!({"tick": at, "len": 8 * BEAT}));
                            run(&mut s, "playlist.pasteTime", json!({"at": at}));
                        }
                        let off = changed(&s, &before, &[at]);
                        assert!(off < 0.01, "{what}, trimmed at {edge}, {command} at {at}: {off}, {:?}", s.project.clips);
                        s.edit().clips = clips;
                    }
                }
            }
        }
        assert!(trimmed >= 14, "{trimmed} clips stayed trimmed");
    }

    #[test]
    fn a_reversed_loop_grown_at_its_start_keeps_its_later_rounds_when_that_is_cut_off_again() {
        let mut s = later_clip(3 * BEAT / 2, &[(sampler::LOOP, 1.0), (sampler::LOOP_START, 0.15), (sampler::LOOP_END, 0.9)]);
        load(&mut s, 5 * RATE as usize / 2);
        let clip = s.trim_start(&s.project.clips[0], BEAT / 3, 1);
        assert!(clip.untrimmed().lead < 0.0, "the case under test: {clip:?}");
        let clip = s.slide_reversed(&clip, 10);
        s.edit().clips[0] = clip.clone();
        let before = played(&s);
        let start = s.trim_start(&s.project.clips[0], 3 * BEAT / 2, 1);
        assert_keeps(&mut s, start, 1.5..2.5, "trimmed");
        s.edit().clips[0] = clip;
        run(&mut s, "playlist.sliceClip", json!({"clip": 0, "tick": 3 * BEAT / 2}));
        let off = changed(&s, &before, &[3 * BEAT / 2]);
        assert!(off < 0.01, "cut: {off}, {:?}", s.project.clips);
    }

    #[test]
    fn a_reversed_clip_stretched_past_what_a_copy_can_be_plays_the_rest_where_it_was() {
        for edge in ["start", "end"] {
            let mut s = later_clip(16 * BEAT, &[(sampler::STRETCH, 1.0), (sampler::TEMPO, 120.0)]);
            run(&mut s, "playlist.clipProps", json!({"clip": 0, "stretch": 4.0, "transpose": 24.0}));
            let clip = s.project.clips[0].clone();
            let middle = clip.start + 4 * BEAT;
            let cut = if edge == "start" { s.trim_start(&clip, middle, 1) } else { s.trim_end(&clip, middle, 1) };
            let kept = if edge == "start" { 5.0..7.0 } else { 1.0..5.0 };
            assert_keeps(&mut s, cut, kept, edge);
        }
    }

    #[test]
    fn a_trimmed_reversed_clip_cut_in_its_silence_keeps_the_fade_it_was_in() {
        let mut s = later_clip(4 * BEAT, &[]);
        // An octave up its sound ends a beat and a half in, on its way through a long fade out.
        s.edit().channels.last_mut().unwrap().pitch = 12.0;
        run(&mut s, "playlist.clipProps", json!({"clip": 0, "fade_out": 7 * BEAT / 2}));
        trim(&mut s, "playlist.cursorStartLater", BEAT);
        assert!(s.project.clips[0].audio.untrimmed.is_some());
        let before = played(&s);
        for at in [5 * BEAT / 2, 3 * BEAT, 4 * BEAT] {
            run(&mut s, "playlist.sliceClip", json!({"clip": 0, "tick": at}));
            assert_eq!(s.project.clips.len(), 2);
            let off = changed(&s, &before, &[at]);
            assert!(off < 0.001, "cut at {at}: {off}, {:?}", s.project.clips);
            run(&mut s, "edit.undo", json!({}));
        }
    }

    /// A reversed clip from the second beat on that starts a beat before its whole play, `len` ticks
    /// long: with that beat, more than the three seconds of its sample.
    fn overlong_clip(len: f64, params: &[(usize, f32)]) -> Session {
        let mut s = later_clip(3 * BEAT, params);
        load(&mut s, 3 * RATE as usize);
        s.edit().clips[0].audio.untrimmed = Some(Untrimmed { lead: -f64::from(BEAT), len });
        s
    }

    #[test]
    fn a_reversed_clip_that_starts_above_the_end_of_its_sample_is_trimmed_and_cut_as_it_plays() {
        let step = [(0, 0.0), (2 * BEAT - 10, 0.0), (2 * BEAT - 9, 5.0)];
        for (what, len, params, pitch) in [
            ("a beat above it", 3 * BEAT, &[][..], None),
            ("half a beat above it", 5 * BEAT / 2, &[], None),
            ("with a delay", 3 * BEAT, &[(sampler::ENV_DELAY, 0.25)], None),
            ("looping", 3 * BEAT, &[(sampler::LOOP, 1.0), (sampler::LOOP_START, 0.4)], None),
            ("with a pitch step before its whole play", 3 * BEAT, &[], Some(step)),
        ] {
            let mut s = overlong_clip(f64::from(len), params);
            if let Some(points) = pitch {
                let channel = s.project.channels.last().unwrap().id;
                automate(&mut s, Target::ChannelPitch { channel }, &points);
            }
            let i = s.project.clips.iter().position(|clip| clip.audio.reversed).unwrap();
            let (whole, before) = (s.project.clips[i].clone(), played(&s));
            for at in [BEAT + 40, 2 * BEAT, 2 * BEAT + 40] {
                let cut = s.trim_start(&whole, at, 1);
                assert_keeps_at(&mut s, i, cut, f64::from(at) / 96.0 + 0.3..3.5, &format!("{what}, from {at}"));
                s.edit().clips[i] = whole.clone();
                run(&mut s, "playlist.sliceClip", json!({"clip": i, "tick": at}));
                let off = difference(&s, &before, f64::from(at) / 96.0 + 0.3..3.5);
                assert!(off < 0.01, "{what}, sliced at {at}: {off}, {:?}", s.project.clips);
                run(&mut s, "edit.step", json!({"steps": -1}));
            }
            let cut = s.trim_end(&whole, 3 * BEAT, 1);
            assert_keeps_at(&mut s, i, cut, 1.3..3.0, &format!("{what}, to its third beat"));
        }
    }

    #[test]
    fn a_reversed_clip_silent_before_its_whole_play_starts_is_trimmed_as_it_plays() {
        let mut s = overlong_clip(f64::from(3 * BEAT), &[]);
        let channel = s.project.channels.last().unwrap().id;
        automate(&mut s, Target::ChannelPitch { channel }, &[(0, 0.0), (2 * BEAT - 12, 5.0)]);
        let i = s.project.clips.iter().position(|clip| clip.audio.reversed).unwrap();
        s.edit().clips[i].offset = 200;
        let cut = s.trim_start(&s.project.clips[i], BEAT + 10, 1);
        assert!(cut.untrimmed().len < 0.0, "the case under test: {cut:?}");
        assert_keeps_at(&mut s, i, cut, 1.12..2.5, "trimmed");
        let reopened: Clip = serde_json::from_str(&serde_json::to_string(&s.project.clips[i]).unwrap()).unwrap();
        assert!(reopened.untrimmed().in_range() && (reopened.untrimmed().len - s.project.clips[i].untrimmed().len).abs() < 1e-9);
    }

    #[test]
    fn a_reversed_clip_that_starts_above_the_end_of_its_sample_slides_from_there() {
        let mut s = overlong_clip(f64::from(3 * BEAT), &[]);
        s.edit().clips[0].offset = 40;
        let before = played(&s);
        let slid = s.slide_reversed(&s.project.clips[0], -24);
        assert_eq!((slid.offset, s.slide_reversed(&slid, 24)), (16, s.simplest(&s.project.clips[0])));
        s.edit().clips[0] = slid;
        let (after, by) = (played(&s), 24 * TICK);
        let off = (BEAT as usize * TICK + 200..3 * RATE as usize).map(|i| (after[i] - before[i + by]).abs()).fold(0.0, f32::max);
        assert!(off < 0.01, "it plays something else: {off}, {:?}", s.project.clips[0]);
    }

    #[test]
    fn the_first_part_of_a_cut_reversed_clip_still_follows_its_pitch() {
        let mut s = overlong_clip(f64::from(3 * BEAT), &[]);
        let clip = s.project.clips[0].clone();
        run(&mut s, "playlist.sliceClip", json!({"clip": 0, "tick": 3 * BEAT / 2}));
        let first = s.project.clips.iter().find(|part| part.start == clip.start).unwrap();
        assert_eq!(first.audio.untrimmed, clip.audio.untrimmed);
    }

    #[test]
    fn a_reversed_clip_trimmed_without_its_sample_plays_the_rest_where_it_was_once_it_is_back() {
        // The clip outlasts its three seconds of sample by one.
        for (offset, at) in [(0, 2 * BEAT), (0, 5 * BEAT / 2), (48, 2 * BEAT)] {
            let mut s = later_clip(4 * BEAT, &[]);
            s.edit().clips[0].offset = offset;
            let (whole, before) = (s.project.clips[0].clone(), played(&s));
            let sample = std::mem::replace(&mut s.edit().channels.last_mut().unwrap().plugin.sample, "gone.wav".into());
            let trims = [s.trim_start(&whole, at, 1), s.trim_end(&whole, at, 1), s.trim_start(&whole, whole.start, 1)];
            s.edit().channels.last_mut().unwrap().plugin.sample = sample;
            assert_eq!(trims[2], whole, "nothing was trimmed off it");
            for (cut, beats) in trims.into_iter().zip([at as f64 / 96.0..3.4, 1.0..at as f64 / 96.0]) {
                s.edit().clips[0] = cut;
                let off = difference(&s, &before, beats);
                assert!(off < 0.01, "offset {offset}, trimmed at {at}: {off}, {:?}", s.project.clips[0]);
            }
        }
    }

    #[test]
    fn a_part_cut_off_a_reversed_clip_is_trimmed_as_any_other() {
        for (pitch, at) in [(0.0, 2 * BEAT), (12.0, 3 * BEAT / 2), (12.0, 4 * BEAT), (-7.0, 3 * BEAT)] {
            let mut s = later_clip(4 * BEAT, &[]);
            s.edit().channels.last_mut().unwrap().pitch = pitch;
            run(&mut s, "playlist.clipProps", json!({"clip": 0, "fade_out": 2 * BEAT}));
            run(&mut s, "playlist.sliceClip", json!({"clip": 0, "tick": at}));
            let before = played(&s);
            for i in 0..s.project.clips.len() {
                let clip = s.project.clips[i].clone();
                let middle = clip.start + clip.len / 2;
                let start = s.trim_start(&clip, middle, 1);
                assert_eq!((start.start, start.end()), (middle, clip.end()));
                s.edit().clips[i] = start.clone();
                let kept = &before[..];
                let after = played(&s);
                let sounds = middle as usize * TICK + RATE as usize / 20..(clip.end() as usize * TICK).min(after.len()) - 2;
                let off = sounds.map(|j| (j - 1..=j + 1).map(|k| (kept[j] - after[k]).abs()).fold(f32::MAX, f32::min)).fold(0.0, f32::max);
                assert!(off < 0.01, "{pitch} {at}: {off} {clip:?} {start:?}");
                assert_eq!(s.trim_start(&start, clip.start, 1), clip, "it takes back what it gave up");
                s.edit().clips[i] = clip;
            }
        }
    }

    #[test]
    fn a_whole_play_at_the_end_of_time_is_still_there_in_the_reopened_file() {
        let limit = f64::from(MAX_TICK);
        let edits = [
            ("playlist.split", json!({"clips": [0], "tick": 1})),
            ("playlist.clipProps", json!({"clip": 0, "stretch": 4.0, "resample": true})),
            ("playlist.cursorStartLater", json!({"tick": 0, "track": 0, "step": BEAT / 2})),
        ];
        for (command, params) in edits {
            let mut s = reversed_clip(BEAT);
            run(&mut s, "playlist.setClip", json!({"clip": 0, "untrimmed": {"lead": limit, "len": limit}}));
            run(&mut s, command, params);
            let mut reopened = (*s.project).clone();
            assert_eq!((reopened.sanitise(), &reopened.clips), (Vec::new(), &s.project.clips), "{command}");
        }
    }

    #[test]
    fn a_trimmed_reversed_clip_turned_around_or_stretched_plays_its_part_of_the_sample() {
        let mut s = reversed_clip(4 * BEAT);
        // Of three seconds and a silent one, the last two of sound stay.
        trim(&mut s, "playlist.cursorStartLater", 0);
        let [_, second, first, _] = heard(&s);
        run(&mut s, "playlist.clipProps", json!({"clip": 0, "stretch": 0.5, "resample": true}));
        assert_eq!((s.project.clips[0].start, s.project.clips[0].len), (BEAT, 3 * BEAT / 2));
        let out = played(&s);
        let loudest = |from: usize, to: usize| out[from * RATE as usize / 10..to * RATE as usize / 10].iter().fold(0.0_f32, |top, x| top.max(x.abs()));
        assert!((loudest(11, 14) - second).abs() < 0.01 && (loudest(16, 19) - first).abs() < 0.01 && loudest(21, 25) < 0.001);
        run(&mut s, "edit.step", json!({"steps": -1}));
        trim(&mut s, "playlist.cursorEndEarlier", BEAT);
        run(&mut s, "playlist.clipProps", json!({"clip": 0, "reversed": false}));
        assert_heard(&s, [0.0, first, second, 0.0]);
        assert_eq!(s.project.clips[0].audio.untrimmed, None);
    }

    #[test]
    fn a_start_trimmed_near_the_end_of_the_sound_keeps_the_last_of_it_and_the_clips_end() {
        let mut s = reversed_clip(4 * BEAT);
        // One tick of sound is left after the first beat.
        s.add_sample("take.wav", AudioBuffer { sample_rate: RATE, channels: vec![vec![0.2; 97 * TICK]] });
        let (whole, before) = (s.project.clips[0].clone(), played(&s));
        for least in [1, BEAT] {
            let cut = s.trim_start(&whole, BEAT, least);
            assert_eq!((cut.start, cut.end()), (BEAT, whole.end()));
            s.edit().clips[0] = cut;
            let (after, tick) = (played(&s), 96 * TICK..97 * TICK);
            // (Its first half is the fade in at the cut.)
            assert!(tick.skip(TICK / 2).all(|i| before[i] > 0.1 && (before[i] - after[i]).abs() < 0.001));
        }
    }

    #[test]
    fn a_reversed_clip_of_a_sampler_that_follows_the_tempo_plays_the_rest_where_it_was() {
        let mut s = reversed_clip(4 * BEAT);
        // Made for 80 BPM, the sample takes four seconds at 60.
        let sampler = &mut s.edit().channels.last_mut().unwrap().plugin;
        assert!(sampler.set(sampler::STRETCH, 1.0) && sampler.set(sampler::TEMPO, 80.0));
        assert_trims_keep_the_rest(&mut s);
    }

    #[test]
    fn a_reversed_clip_whose_sound_is_trimmed_off_its_start_is_silent_until_it_grows_back() {
        let mut s = reversed_clip(4 * BEAT);
        // Three octaves up, the sample is over within the first beat.
        s.edit().channels.last_mut().unwrap().pitch = 36.0;
        let whole = s.project.clips[0].clone();
        trim(&mut s, "playlist.cursorStartLater", 0);
        assert_eq!((s.project.clips[0].start, s.project.clips[0].len), (BEAT, 3 * BEAT));
        assert_heard(&s, [0.0; BEATS]);
        trim(&mut s, "playlist.cursorStartEarlier", BEAT);
        assert_eq!(s.project.clips[0], whole);
    }

    /// A reversed clip as long as `reversed_clip` of a sampler that loops as `params` say.
    fn looping_clip(len: Tick, params: &[(usize, f32)]) -> Session {
        let mut s = reversed_clip(len);
        let sampler = &mut s.edit().channels.last_mut().unwrap().plugin;
        assert!(sampler.set(sampler::LOOP, 1.0) && params.iter().all(|&(param, value)| sampler.set(param, value)));
        s
    }

    #[test]
    fn a_reversed_clip_that_loops_plays_its_later_rounds_where_they_were() {
        let mut s = looping_clip(3 * BEAT, &[]);
        let [third, second, first, _] = heard(&s);
        // Its end grows into the next round, and gives it back.
        trim(&mut s, "playlist.cursorEndLater", 0);
        assert_heard(&s, [third, second, first, third]);
        // (It starts with the end of its sample: the start stays.)
        let whole = s.project.clips[0].clone();
        trim(&mut s, "playlist.cursorStartEarlier", 0);
        assert_eq!(s.project.clips[0], whole);
        // With the first round trimmed off its start, the next one stays.
        let trimmed = s.trim_start(&whole, 3 * BEAT, 1);
        s.edit().clips[0] = trimmed;
        assert_heard(&s, [0.0, 0.0, 0.0, third]);
    }

    #[test]
    fn a_start_trimmed_anywhere_in_a_loop_keeps_every_round_after_it() {
        let loops = [(sampler::LOOP, 1.0), (sampler::LOOP, 2.0), (sampler::CROSSFADE, 500.0), (sampler::LOOP_START, 0.5)];
        for (param, pitch) in loops.into_iter().flat_map(|param| [(param, 0.0), (param, 5.0)]) {
            let mut s = looping_clip(9 * BEAT, &[param]);
            load(&mut s, 3 * RATE as usize);
            s.edit().channels.last_mut().unwrap().pitch = pitch;
            let (whole, before) = (s.project.clips[0].clone(), played(&s));
            for start in [1, 3, 4, 7] {
                let cut = s.trim_start(&whole, start * BEAT, BEAT);
                assert_eq!((cut.start, cut.end()), (start * BEAT, whole.end()));
                s.edit().clips[0] = cut;
                let off = difference(&s, &before, f64::from(start)..9.0);
                assert!(off < 0.001, "{param:?} at {pitch} from beat {start} on: {off}");
            }
        }
    }

    #[test]
    fn a_reversed_loop_shortened_at_its_end_grows_back() {
        let mut s = looping_clip(4 * BEAT, &[]);
        s.edit().channels.last_mut().unwrap().pitch = 5.0;
        let whole = s.project.clips[0].clone();
        let short = s.trim_end(&whole, BEAT, 1);
        assert_eq!(s.trim_end(&short, 4 * BEAT, 1), whole);
        s.edit().clips[0] = short;
        (0..3).for_each(|_| trim(&mut s, "playlist.cursorEndLater", 0));
        assert_eq!(s.project.clips[0], whole);
    }

    #[test]
    fn many_small_trims_play_what_one_does() {
        // (28,780 and 28,850 frames end between two ticks.)
        for (frames, pitch) in [(3 * RATE as usize, -12.0), (28_780, 5.0), (28_850, -5.0)] {
            let mut s = reversed_clip(4 * BEAT);
            load(&mut s, frames);
            s.edit().channels.last_mut().unwrap().pitch = pitch;
            let (whole, before) = (s.project.clips[0].clone(), played(&s));
            for edge in [2 * BEAT, 2 * BEAT + 1, BEAT] {
                let ends = (edge..whole.end()).rev().fold(whole.clone(), |clip, to| s.trim_end(&clip, to, 1));
                let starts = (1..=edge).fold(whole.clone(), |clip, to| s.trim_start(&clip, to, 1));
                for (cut, small) in [(s.trim_end(&whole, edge, 1), ends), (s.trim_start(&whole, edge, 1), starts)] {
                    assert_eq!((cut.start, cut.len), (small.start, small.len));
                    let kept = f64::from(cut.start) / f64::from(BEAT)..f64::from(cut.end()) / f64::from(BEAT);
                    for clip in [cut, small] {
                        s.edit().clips[0] = clip;
                        let off = difference(&s, &before, kept.clone());
                        assert!(off < 0.001, "{frames} frames at {pitch}: {off}, {:?}", s.project.clips[0]);
                    }
                }
            }
        }
    }

    #[test]
    fn reversed_clips_shortened_by_their_length_play_the_rest_where_it_was() {
        let mut s = reversed_clip(3 * BEAT);
        let [third, second, first, _] = heard(&s);
        run(&mut s, "playlist.setClip", json!({"clips": [0], "dlen": -i64::from(BEAT)}));
        assert_heard(&s, [third, second, 0.0, 0.0]);
        run(&mut s, "playlist.setClip", json!({"clips": [0], "dlen": BEAT}));
        assert_heard(&s, [third, second, first, 0.0]);
    }

    #[test]
    fn a_reversed_clip_longer_than_its_sample_plays_the_rest_where_it_was() {
        let mut s = reversed_clip(4 * BEAT);
        let [third, second, first, silence] = heard(&s);
        assert!(first > 0.01 && silence < 0.001, "it outlasts its sample: {:?}", heard(&s));
        // The silence is cut off its end first, then the sound.
        trim(&mut s, "playlist.cursorEndEarlier", 0);
        assert_heard(&s, [third, second, first, 0.0]);
        trim(&mut s, "playlist.cursorEndEarlier", 0);
        assert_heard(&s, [third, second, 0.0, 0.0]);
        run(&mut s, "edit.step", json!({"steps": -2}));
        trim(&mut s, "playlist.cursorStartLater", 0);
        assert_heard(&s, [0.0, second, first, 0.0]);
    }
}
