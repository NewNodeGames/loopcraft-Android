use super::*;
use loopcraft_project::{AudioProps, AutoPoint, AutomationClip, Channel, Clip, CurveMode, EffectSlot, Plugin, PluginKind, Untrimmed, sampler};

const RATE: usize = 8000;

/// A four-second audio clip of `sample` at 60 BPM (a beat is a second), played as `audio` asks.
pub(super) fn song(sample: Vec<f32>, audio: AudioProps) -> (Arc<Project>, Arc<SampleBank>) {
    let mut p = Project { tempo: 60.0, ..Project::default() };
    let mut plugin = Plugin::new(PluginKind::Sampler);
    plugin.sample = "take".into();
    let ch = p.add_channel(Channel { plugin, volume: 1.0, ..Channel::default() }).unwrap();
    let source = ClipSource::Audio { channel: p.channels[ch].id };
    p.clips.push(Clip { track: 0, start: 0, len: PPQ * 4, offset: 0, source, muted: false, group: 0, audio });
    let mut bank = SampleBank::new();
    bank.insert("take".into(), Arc::new(AudioBuffer { sample_rate: RATE as u32, channels: vec![sample] }));
    (Arc::new(p), Arc::new(bank))
}

fn play(sample: Vec<f32>, audio: AudioProps) -> Vec<f32> {
    let (project, bank) = song(sample, audio);
    render_offline(project, bank, RATE as u32, PlayMode::Song, 0.0).channels.swap_remove(0)
}

fn steady() -> Vec<f32> {
    vec![0.5; RATE * 4]
}

#[test]
fn a_clip_gain_scales_the_clip() {
    let plain = play(steady(), AudioProps::default());
    let quiet = play(steady(), AudioProps { gain: -6.0206, ..AudioProps::default() });
    let loud = play(steady(), AudioProps { gain: 6.0206, ..AudioProps::default() });
    for at in [10, RATE, RATE * 3] {
        assert!(
            (plain[at] - 0.5).abs() < 1e-3 && (quiet[at] - 0.25).abs() < 1e-3 && (loud[at] - 1.0).abs() < 1e-3,
            "{at}: {} {} {}",
            plain[at],
            quiet[at],
            loud[at]
        );
    }
    // A gain no file should hold is held to the range, and the master to full scale.
    let absurd = play(steady(), AudioProps { gain: 900.0, ..AudioProps::default() });
    assert!(absurd.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
}

#[test]
fn clip_fades_shape_the_envelope_without_a_step() {
    // In over the first second, out over the last two.
    let faded = AudioProps { fade_in: PPQ, fade_out: PPQ * 2, ..AudioProps::default() };
    let out = play(steady(), faded);
    let near = |at: usize, want: f32| assert!((out[at] - want).abs() < 2e-3, "frame {at}: {} is not {want}", out[at]);
    near(0, 0.0);
    near(RATE / 2, 0.25);
    near(RATE, 0.5);
    near(RATE * 3 / 2, 0.5);
    near(RATE * 3, 0.25);
    near(RATE * 4 - 1, 0.0);
    let step = out.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max);
    assert!(step < 1e-3, "the ramps are click-free: {step}");

    // Playback that starts inside the clip is as far into the fade as the clip is.
    let (project, bank) = song(steady(), faded);
    let mut r = Renderer::new(project, bank, RATE as f32);
    r.mode = PlayMode::Song;
    r.seek(f64::from(PPQ) / 2.0);
    r.play();
    let mut block = [0.0f32; 64];
    r.render(&mut block);
    // Read past the sampler envelope's half-millisecond attack.
    assert!((block[40] - 0.25).abs() < 2e-3, "{}", block[40]);
}

#[test]
fn a_reversed_clip_plays_the_mirror_image() {
    let ramp: Vec<f32> = (0..RATE * 4).map(|i| i as f32 / (RATE * 8) as f32).collect();
    let forwards = play(ramp.clone(), AudioProps::default());
    let backwards = play(ramp.clone(), AudioProps { reversed: true, ..AudioProps::default() });
    let last = ramp.len() - 1;
    // (Past the sampler envelope's half-millisecond attack.)
    for at in [8, 100, RATE, RATE * 3, last - 100] {
        assert!((forwards[at] - ramp[at]).abs() < 1e-3, "forwards at {at}: {}", forwards[at]);
        assert!((backwards[at] - ramp[last - at]).abs() < 1e-3, "backwards at {at}: {} is not {}", backwards[at], ramp[last - at]);
    }
    // Reversed with a fade in: the loud end of the ramp comes first, and comes in from nothing.
    let both = play(ramp, AudioProps { reversed: true, fade_in: PPQ, ..AudioProps::default() });
    assert!(both[0].abs() < 1e-3 && (both[RATE * 2] - backwards[RATE * 2]).abs() < 1e-3);
}

#[test]
fn at_half_speed_an_audio_clip_keeps_to_the_beats_the_playhead_plays() {
    // A level of its own on each beat (a second each at 60 BPM).
    let marked: Vec<f32> = (0..RATE * 4).map(|i| 0.1 * (i / RATE + 1) as f32).collect();
    let (project, bank) = song(marked, AudioProps::default());
    let level = |beat: f64| 0.1 * (beat.floor() as f32 + 1.0);
    // What is heard `secs` on from where `r` is.
    let after = |r: &mut Renderer, secs: f64| {
        let mut out = vec![0.0f32; 2 * (secs * RATE as f64) as usize];
        r.render(&mut out);
        out[out.len() - 2]
    };
    let renderer = |half: bool, from: u32| {
        let mut r = Renderer::new(project.clone(), bank.clone(), RATE as f32);
        r.mode = PlayMode::Song;
        r.set_half_speed(half);
        r.seek(f64::from(from * PPQ));
        r.play();
        r
    };
    // From the start and from a seek into the clip, at full and at half speed (a beat is two seconds).
    for (half, from) in [(false, 0), (true, 0), (false, 2), (true, 2)] {
        let beat_secs = if half { 2.0 } else { 1.0 };
        for beat in from..4 {
            let at = f64::from(beat) + 0.5;
            let heard = after(&mut renderer(half, from), (at - f64::from(from)) * beat_secs);
            assert!((heard - level(at)).abs() < 2e-3, "half {half}, from beat {from}, at beat {at}: {heard}");
        }
    }
    // Turned on while playing, the clip goes on from where the song is, at the new speed.
    let mut r = renderer(false, 0);
    after(&mut r, 1.5);
    r.set_half_speed(true);
    let heard = [after(&mut r, 0.5), after(&mut r, 1.0)];
    assert!((heard[0] - level(1.75)).abs() < 2e-3 && (heard[1] - level(2.25)).abs() < 2e-3, "{heard:?}");
}

#[test]
fn at_half_speed_a_reversed_clip_plays_the_part_of_its_sample_it_shows() {
    // A level of its own in each second of the sample; the clip shows the middle two (0.2, 0.3),
    // so reversed it plays 0.3 over its first beat and 0.2 over its second.
    let marked: Vec<f32> = (0..RATE * 4).map(|i| 0.1 * (i / RATE + 1) as f32).collect();
    let (project, bank) = song(marked, AudioProps { reversed: true, ..AudioProps::default() });
    let mut p = (*project).clone();
    (p.clips[0].offset, p.clips[0].len) = (PPQ, PPQ * 2);
    let project = Arc::new(p);
    let level = |beat: f64| if beat < 1.0 { 0.3 } else { 0.2 };
    // From the start and from seeks into either beat, at full and at half speed (a beat is two seconds).
    for half in [false, true] {
        let beat_secs = if half { 2.0 } else { 1.0 };
        for from in [0.0, 0.5, 1.25] {
            for at in [0.25, 0.75, 1.5, 1.75].into_iter().filter(|at| *at > from) {
                let mut r = Renderer::new(project.clone(), bank.clone(), RATE as f32);
                r.mode = PlayMode::Song;
                r.set_half_speed(half);
                r.seek(from * f64::from(PPQ));
                r.play();
                let mut out = vec![0.0f32; 2 * ((at - from) * beat_secs * RATE as f64) as usize];
                r.render(&mut out);
                let heard = out[out.len() - 2];
                assert!((heard - level(at)).abs() < 2e-3, "half {half}, from beat {from}, at beat {at}: {heard}");
            }
        }
    }
}

#[test]
fn a_part_of_a_reversed_clip_plays_what_the_whole_does_there() {
    // A second and a half of sound, which the clip outlasts.
    let rising = || (0..RATE * 3 / 2).map(|i| 0.1 + 0.8 * i as f32 / RATE as f32 / 1.5).collect::<Vec<_>>();
    let loops = [(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (2.0, 0.0, 0.0), (1.0, 0.3, 0.0), (2.0, 0.3, 0.0), (1.0, 0.3, 120.0)];
    for ((looped, from, cross), pitch) in loops.into_iter().flat_map(|l| [0.0, 7.0, -5.0].map(|pitch| (l, pitch))) {
        let (mut project, bank) = song(rising(), AudioProps { reversed: true, ..AudioProps::default() });
        let channel = Arc::make_mut(&mut project).channels.last_mut().unwrap();
        channel.pitch = pitch;
        for (param, value) in [(sampler::LOOP, looped), (sampler::LOOP_START, from), (sampler::CROSSFADE, cross)] {
            channel.plugin.set(param, value);
        }
        let whole = render_offline(project.clone(), bank.clone(), RATE as u32, PlayMode::Song, 0.0).channels.swap_remove(0);
        for start in [PPQ / 2, 2 * PPQ, 3 * PPQ + 1] {
            let mut part = (*project).clone();
            (part.clips[0].start, part.clips[0].len) = (start, 4 * PPQ - start);
            part.clips[0].audio.untrimmed = Some(Untrimmed { lead: f64::from(start), len: f64::from(4 * PPQ) });
            let from_part = render_offline(Arc::new(part), bank.clone(), RATE as u32, PlayMode::Song, 0.0).channels.swap_remove(0);
            // And so does playback that starts there.
            let mut seeked = render_span(project.clone(), bank.clone(), RATE as u32, PlayMode::Song, Some((start, 4 * PPQ)), 0.0).0.channels.swap_remove(0);
            seeked.splice(0..0, vec![0.0; (start as usize * RATE).div_ceil(PPQ as usize)]);
            let kept = (start as usize * RATE).div_ceil(PPQ as usize) + 100..4 * RATE - 100;
            for (what, part) in [("the part", from_part), ("a seek", seeked)] {
                // (It starts on a whole frame, so it may be one off.)
                let shifted = |by: usize| kept.clone().map(|i| (whole[i] - part[i + by - 1]).abs()).fold(0.0, f32::max);
                let off = shifted(0).min(shifted(1)).min(shifted(2));
                assert!(off < 2e-3, "{what} from {start}, loop {looped} from {from} crossing {cross}, at {pitch}: {off}");
            }
        }
    }
}

/// A sound that is nowhere the same twice.
fn rising() -> Vec<f32> {
    (0..RATE * 4).map(|i| 0.1 + 0.2 * i as f32 / RATE as f32).collect()
}

/// Has a curve hold the pitch of the last channel at 0, and an octave up from tick `at` on.
fn octave_up_from(p: &mut Project, at: u32) {
    place_pitches(p, &[(0, 0.0), (at, 12.0)], (0, PPQ * 4));
}

/// Places a curve from tick `start` to `end` that holds the last channel at each of the `pitches` until the next.
fn place_pitches(p: &mut Project, pitches: &[(u32, f32)], (start, end): (u32, u32)) {
    let target = Target::ChannelPitch { channel: p.channels.last().unwrap().id };
    let scale = p.automation_scale(&target).unwrap();
    let point = |&(tick, pitch): &(u32, f32)| AutoPoint { tick, value: scale.level(pitch), mode: CurveMode::Hold, ..AutoPoint::default() };
    p.automation.push(AutomationClip { points: pitches.iter().map(point).collect(), target, ..AutomationClip::default() });
    let (index, clip) = (p.automation.len() - 1, p.clips[0].clone());
    p.clips.push(Clip { track: 1, start, len: end - start, source: ClipSource::Automation { index }, audio: AudioProps::default(), ..clip });
}

/// Two seconds of the song from tick `from` on, in blocks of 128 frames.
fn heard_from(project: &Arc<Project>, bank: &Arc<SampleBank>, from: u32) -> Vec<f32> {
    let mut r = Renderer::new(project.clone(), bank.clone(), RATE as f32);
    r.mode = PlayMode::Song;
    r.seek(f64::from(from));
    r.play();
    let mut out = vec![0.0f32; 2 * 2 * RATE];
    out.chunks_mut(2 * 128).for_each(|block| r.render(block));
    out
}

fn furthest(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max)
}

#[test]
fn a_reversed_clip_keeps_the_settings_its_whole_play_starts_with() {
    // From before the clip, whose first block starts right at the step, and from inside the clip past the step.
    for (step, from) in [(PPQ, 0), (PPQ * 3 / 2, PPQ * 2)] {
        for untrimmed in [None, Some(Untrimmed { lead: 0.0, len: f64::from(PPQ * 3) })] {
            let (mut project, bank) = song(rising(), AudioProps { reversed: true, untrimmed, ..AudioProps::default() });
            let p = Arc::make_mut(&mut project);
            (p.clips[0].start, p.clips[0].len) = (PPQ, PPQ * 2);
            // A frame is a 64th of a tick, so a block starts right on every beat.
            p.tempo = 78.125;
            let mut kept = project.clone();
            octave_up_from(Arc::make_mut(&mut kept), PPQ * 5);
            octave_up_from(Arc::make_mut(&mut project), step);
            let (heard, want) = (heard_from(&project, &bank, from), heard_from(&kept, &bank, from));
            let off = furthest(&heard, &want);
            assert!(furthest(&want, &vec![0.0; want.len()]) > 0.1 && off < 1e-3, "a step at {step}, from {from}, {untrimmed:?}: {off}");
        }
    }
}

#[test]
fn a_reversed_clip_starts_with_the_automation_placed_where_it_does() {
    // Played from before the clip, from right where it starts, and from inside it.
    for from in [0, PPQ, PPQ * 2] {
        for untrimmed in [None, Some(Untrimmed { lead: 0.0, len: f64::from(PPQ * 3) })] {
            let (mut project, bank) = song(rising(), AudioProps { reversed: true, untrimmed, ..AudioProps::default() });
            let p = Arc::make_mut(&mut project);
            (p.clips[0].start, p.clips[0].len) = (PPQ, PPQ * 2);
            // A frame is a 64th of a tick, so a block starts right on every beat.
            p.tempo = 78.125;
            let mut kept = project.clone();
            place_pitches(Arc::make_mut(&mut kept), &[(0, 12.0)], (0, PPQ * 4));
            let p = Arc::make_mut(&mut project);
            place_pitches(p, &[(0, 12.0)], (PPQ, PPQ * 4));
            place_pitches(p, &[(0, -5.0)], (0, PPQ));
            let (heard, want) = (heard_from(&project, &bank, from), heard_from(&kept, &bank, from));
            let off = furthest(&heard, &want);
            assert!(furthest(&want, &vec![0.0; want.len()]) > 0.1 && off < 1e-3, "from {from}, {untrimmed:?}: {off}");
        }
    }
}

#[test]
fn a_controller_that_is_off_leaves_a_trimmed_reversed_clip_the_pitch_it_started_with() {
    let trimmed = AudioProps { reversed: true, untrimmed: Some(Untrimmed { lead: f64::from(PPQ), len: f64::from(PPQ * 3) }), ..AudioProps::default() };
    let (mut project, bank) = song(rising(), trimmed);
    let p = Arc::make_mut(&mut project);
    (p.clips[0].start, p.clips[0].len) = (PPQ, PPQ * 2);
    octave_up_from(p, PPQ / 2);
    let want = heard_from(&project, &bank, 0);
    let link = Some(Target::ChannelPitch { channel: project.channels.last().unwrap().id });
    let controller = |enabled| EffectSlot { plugin: Plugin::new(PluginKind::PeakController), link: link.clone(), enabled, ..EffectSlot::default() };
    let with = |enabled| {
        let mut project = project.clone();
        Arc::make_mut(&mut project).mixer[5].effects.push(controller(enabled));
        heard_from(&project, &bank, 0)
    };
    assert!(furthest(&want, &vec![0.0; want.len()]) > 0.1 && furthest(&with(false), &want) < 1e-6, "off: {}", furthest(&with(false), &want));
    assert!(furthest(&with(true), &want) > 0.01, "on, it drives the pitch");
}

#[test]
fn a_note_cuts_off_a_trimmed_reversed_clip_of_a_late_sampler_where_it_starts() {
    let trimmed = AudioProps { reversed: true, untrimmed: Some(Untrimmed { lead: f64::from(PPQ), len: f64::from(PPQ * 3) }), ..AudioProps::default() };
    let (mut project, bank) = song(rising(), trimmed);
    let p = Arc::make_mut(&mut project);
    (p.clips[0].start, p.clips[0].len) = (PPQ, PPQ * 2);
    let channel = p.channels.last_mut().unwrap();
    // The delay is over before the clip starts, and later than the note in frames.
    channel.plugin.set(sampler::ENV_DELAY, 0.5);
    channel.settings.max_voices = 1.0;
    let (id, clip) = (channel.id, p.clips[0].clone());
    let alone = render_offline(project.clone(), bank.clone(), RATE as u32, PlayMode::Song, 0.0).channels.swap_remove(0);
    let p = Arc::make_mut(&mut project);
    let note = loopcraft_project::Note { start: 0, len: PPQ, key: 60, ..Default::default() };
    p.patterns[0].notes.insert(id, vec![note]);
    // Two ticks on, in the block the clip starts in.
    p.clips.push(Clip { track: 1, start: PPQ + 2, len: PPQ, source: ClipSource::Pattern { index: 0 }, audio: AudioProps::default(), ..clip });
    let cut = render_offline(project, bank, RATE as u32, PlayMode::Song, 0.0).channels.swap_remove(0);
    let (starts, note) = (RATE, RATE + 2 * RATE / PPQ as usize);
    assert!(alone[starts + 50..note].iter().all(|x| x.abs() > 0.05));
    assert!(furthest(&alone[..note], &cut[..note]) < 1e-3, "it plays until the note");
    assert!(cut[note + RATE / 10..note + RATE / 5].iter().all(|x| x.abs() < 1e-3), "and no longer");
}

#[test]
fn a_reversed_clip_plays_at_the_pitch_of_a_wheel_being_written() {
    let heard = |reversed: bool, wheel: bool| {
        let (mut project, bank) = song(rising(), AudioProps { reversed, ..AudioProps::default() });
        let p = Arc::make_mut(&mut project);
        (p.clips[0].start, p.clips[0].len) = (PPQ, PPQ * 2);
        place_pitches(p, &[(0, 0.0)], (0, PPQ * 4));
        let mut r = Renderer::new(project.clone(), bank, RATE as f32);
        r.mode = PlayMode::Song;
        if wheel {
            let ch = project.channels.len() - 1;
            r.bend(ch, 1.0);
            r.bend_written(ch, true);
        }
        r.play();
        let mut out = vec![0.0f32; 2 * 3 * RATE];
        out.chunks_mut(2 * 128).for_each(|block| r.render(block));
        out
    };
    for reversed in [false, true] {
        let off = furthest(&heard(reversed, false), &heard(reversed, true));
        assert!(off > 0.01, "reversed: {reversed}, the wheel is not heard: {off}");
    }
}

#[test]
fn a_reversed_clip_of_a_late_sampler_fades_in_the_same_when_playback_starts_inside_it() {
    let own = AudioProps { reversed: true, fade_in: PPQ * 2, ..AudioProps::default() };
    // All of the delay is the clip's own; then half of it went by before a trimmed clip's start; then all.
    for lead in [0.0, f64::from(PPQ) / 4.0, f64::from(PPQ)] {
        let untrimmed = (lead > 0.0).then_some(Untrimmed { lead, len: f64::from(PPQ * 4) });
        let (mut project, bank) = song(vec![0.5; 8 * RATE], AudioProps { untrimmed, ..own });
        let p = Arc::make_mut(&mut project);
        (p.clips[0].start, p.clips[0].len) = (0, PPQ * 3);
        p.channels.last_mut().unwrap().plugin.set(sampler::ENV_DELAY, 0.5);
        let whole = heard_from(&project, &bank, 0);
        let starts = whole.chunks(2).position(|x| x[0].abs() > 1e-4).unwrap_or_default();
        // Its fade starts with the clip, or with what is left of the delay there.
        let waits = (0.5 - lead / f64::from(PPQ)).max(0.0) * RATE as f64;
        assert!((starts as f64 - waits).abs() < 50.0 && whole[2 * starts].abs() < 0.01, "lead {lead}: from {starts}, not {waits}");
        for from in [PPQ / 4, PPQ] {
            let later = heard_from(&project, &bank, from);
            let at = |i: usize| 2 * (i + (from as usize * RATE / PPQ as usize));
            let off = (RATE / 4..RATE / 2).map(|i| (later[2 * i] - whole[at(i)]).abs()).fold(0.0, f32::max);
            assert!(off < 0.002, "lead {lead}, from {from}: {off}");
        }
    }
}

/// Has the tempo of the song jump at each of the `steps` (tick, BPM).
fn place_tempos(p: &mut Project, steps: &[(u32, f32)]) {
    let scale = p.automation_scale(&Target::Tempo).unwrap();
    let point = |&(tick, bpm): &(u32, f32)| AutoPoint { tick, value: scale.level(bpm), mode: CurveMode::Hold, ..AutoPoint::default() };
    p.automation.push(AutomationClip { points: steps.iter().map(point).collect(), target: Target::Tempo, ..AutomationClip::default() });
    let (index, clip) = (p.automation.len() - 1, p.clips[0].clone());
    p.clips.push(Clip { track: 2, start: 0, len: PPQ * 5, source: ClipSource::Automation { index }, audio: AudioProps::default(), ..clip });
}

/// The level of the song at each of its first five beats' ticks from `from` on, played from there.
fn levels_from(project: &Arc<Project>, bank: &Arc<SampleBank>, from: u32) -> Vec<f32> {
    let mut r = Renderer::new(project.clone(), bank.clone(), RATE as f32);
    r.mode = PlayMode::Song;
    r.seek(f64::from(from));
    r.play();
    let tempos = r.tempos.clone();
    let frame = |tick: u32| ((tempos.secs(project, f64::from(tick)) - tempos.secs(project, f64::from(from))) * RATE as f64).ceil() as usize;
    let mut out = vec![0.0f32; 2 * (frame(PPQ * 5) + 1)];
    out.chunks_mut(2 * 128).for_each(|block| r.render(block));
    (from..PPQ * 5).map(|tick| out[2 * frame(tick)]).collect()
}

#[test]
fn the_fades_of_a_late_sampler_stay_where_they_were_across_a_tempo_change() {
    const END: u32 = PPQ * 3;
    // The tempo changes once the sampler has waited, while it does, both, and past the cut; or never.
    let tempos: [&[(u32, f32)]; 5] =
        [&[(0, 60.0), (96, 120.0)], &[(0, 50.0), (24, 140.0)], &[(0, 60.0), (20, 150.0), (150, 70.0)], &[(0, 90.0), (230, 45.0)], &[(0, 60.0)]];
    for (steps, (fade_in, fade_out)) in tempos.into_iter().flat_map(|steps| [(0, 192), (192, 0), (120, 120)].map(|fades| (steps, fades))) {
        let (mut project, bank) = song(vec![0.5; 20 * RATE], AudioProps { reversed: true, fade_in, fade_out, ..AudioProps::default() });
        let p = Arc::make_mut(&mut project);
        p.clips[0].len = END;
        p.channels.last_mut().unwrap().plugin.set(sampler::ENV_DELAY, 0.5);
        place_tempos(p, steps);
        let whole = levels_from(&project, &bank, 0);
        for lead in [0, 30, 96, 192] {
            let mut trimmed = project.clone();
            let clip = &mut Arc::make_mut(&mut trimmed).clips[0];
            (clip.start, clip.len) = (lead, END - lead);
            clip.audio.untrimmed = (lead > 0).then_some(Untrimmed { lead: f64::from(lead), len: f64::from(END) });
            let own = levels_from(&trimmed, &bank, 0);
            // Compares what plays from tick `from` on, but for the attack, until the clip ends, and when that dies away.
            let assert_same = |what: &str, played: &[f32], want: &[f32], from: u32| {
                let sounds = played.iter().position(|x| x.abs() > 1e-3).unwrap() + 4;
                let kept = sounds..(END - from) as usize;
                let off = furthest(&played[kept.clone()], &want[kept]);
                assert!(off < 0.003, "{steps:?}, fades {fade_in} and {fade_out}, trimmed by {lead}, {what}: {off}");
                let last = |levels: &[f32]| levels.iter().rposition(|x| x.abs() > 1e-3).unwrap();
                assert!(
                    last(played).abs_diff(last(want)) <= 1,
                    "{steps:?}, trimmed by {lead}, {what}: it ends after {} ticks, not {}",
                    last(played),
                    last(want)
                );
            };
            // Its fade in starts with it: only its fade out is that of the whole clip.
            if fade_in == 0 {
                assert_same("as the whole clip", &own[lead as usize..], &whole[lead as usize..], lead);
            }
            for from in [lead + 10, lead + 60, 250] {
                assert_same(&format!("played from {from}"), &levels_from(&trimmed, &bank, from), &own[from as usize..], from);
            }
        }
    }
}

#[test]
fn a_trimmed_part_of_a_late_sampler_stops_where_the_next_part_starts() {
    // Cut at a marker at its end, and trimmed past the delay and a tempo change.
    let marker_slice = Some(loopcraft_project::MarkerSlice { after: PPQ, ..Default::default() });
    let untrimmed = Some(Untrimmed { lead: f64::from(PPQ * 2), len: f64::from(PPQ * 3) });
    let (mut project, bank) = song(vec![0.5; 20 * RATE], AudioProps { reversed: true, marker_slice, untrimmed, ..AudioProps::default() });
    let p = Arc::make_mut(&mut project);
    (p.clips[0].start, p.clips[0].len) = (PPQ * 2, PPQ);
    p.channels.last_mut().unwrap().plugin.set(sampler::ENV_DELAY, 0.5);
    place_tempos(p, &[(0, 60.0), (PPQ, 120.0)]);
    for from in [0, PPQ * 5 / 2] {
        let last = levels_from(&project, &bank, from).iter().rposition(|x| x.abs() > 1e-3).unwrap() as u32 + from;
        assert!(last.abs_diff(PPQ * 3) <= 2, "played from {from}, it stops at tick {last}");
    }
}
