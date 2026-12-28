//! Clip lane data for one track, and the commands its events run: what each clip shows (its name
//! with the gain and frozen suffixes, its own colour, an audio clip's sample, gain and fades, an
//! automation clip's curve), the painter of what lies inside a clip (the notes of a pattern, the
//! waveform and fade ramps of a sound, the X where two clips cross over, a group's bracket), the
//! gain and fade handles' edits, and the clip menu.

use std::cell::{Cell, OnceCell, RefCell};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

use craft::behavior::{CancelReason, EditEvent, EditEvents, SelectionChange};
use craft::time::{Tick, TimeRange};
use craft::timeline::ui::stack::TrackEvent;
use craft::timeline::ui::{ClipContent, ClipFace, ClipHandleEdit, ContextTarget, LineOwner, ValueLineEdit};
use craft::timeline::{ClipEdge, ClipEdit, ClipHandles, ClipId, ClipInfo, TrackId, TrimKind, ValueLineInfo};
use craft::ui::contract::{Props as _, Show as _};
use craft::ui::display::Divider;
use craft::ui::menu::{Menu, MenuItem};
use craft::ui::primitives::{ContentPainterCx, PaintShape, StrokeWidth};
use craft::ui::runtime::env::Label;
use craft::ui::style::DataColor;
use egui::{Pos2, Rect, Ui, pos2, vec2};
use loopcraft_dsp::AudioBuffer;
use loopcraft_engine::views::Tool;
use loopcraft_project::{AudioProps, CLIP_GAIN_DB, Clip, ClipSource, FadeCurve, PPQ, Project, sampler};
use serde_json::{Value, json};

use super::{ClipDrag, ClipMenuAt, ClipPlace, ReversedDrag};
use crate::{LoopcraftApp, autocurve, gesture, grid, plots, rack};

/// The clip menu's rows are `playlist.menu.<item>`; an automation point's are `playlist.point.<item>`.
const MENU: &str = "playlist.menu";
const POINT_MENU: &str = "playlist.point";
/// The gains the clip menu offers (dB).
const CLIP_GAINS: [f32; 6] = [-12.0, -6.0, -3.0, 0.0, 3.0, 6.0];
/// The cut at which a clip's gain line has reached the foot of the clip: the gain handle's 0 to 1
/// position runs from 0 dB at the top to this at the foot.
const GAIN_FLOOR: f32 = -24.0;
/// The decibels a point of vertical drag on a clip's gain handle is worth.
const GAIN_PER_POINT: f32 = 0.25;
/// How far an Alt-drag on a fade handle goes up or down before the fade bends, in the −1 to 1
/// travel the lane reports (6 points of a snap reach of about 12): up bends it to equal power,
/// down to an S, and inside the band it is a straight line.
const BEND: f32 = 0.5;
/// The straight pieces a bent fade is drawn in.
const FADE_STEPS: usize = 12;
/// The most peak columns one waveform is reduced to, however far the view is zoomed in.
const MAX_COLUMNS: usize = 4096;
/// At most four MiB of peak pairs per playlist viewport. A collision replaces
/// the previous entry. The derived store compares the full sample key on every read.
const WAVE_SLOTS: u64 = 128;
/// How far a group's bracket rises at each end, as a share of the clip picture's height.
const BRACKET_LEG: f32 = 0.25;
/// The hint of an automation clip under the pencil: it is drawn in, not moved about.
const CURVE_HINT: &str = "Automation clip: click to add a point, drag a point, drag the middle of a stretch to bend it. Right-click a point for its menu; double-click opens the curve's editor";

/// What one shown clip of the lane owns for the `ClipInfo` that borrows it.
struct Shown {
    /// The clip's index in the project: its `ClipId` and its key `playlist.clip<i>`.
    index: usize,
    /// The name, with the gain and frozen suffixes.
    name: String,
    /// The free colour of what the clip plays.
    color: [u8; 3],
    /// Neither the clip nor its track is muted.
    enabled: bool,
    /// An audio clip's sample.
    sample: Option<Sample>,
}

/// Keep the channel index with the buffer so clips can borrow the sample name
/// from their project without copying every path on every layout pass.
struct Sample {
    channel: usize,
    revision: u64,
    buffer: Arc<AudioBuffer>,
    /// What of it the clip plays, its channel drawn and its frames: all of the first channel, or
    /// those of a sampler that plays only part of its file ([`loopcraft_project::Plugin::part`]).
    part: (usize, std::ops::Range<usize>),
}

impl Sample {
    fn of(session: &loopcraft_engine::Session, project: &Project, id: u32) -> Option<Self> {
        let channel = project.channels.iter().position(|c| c.id == id)?;
        let plugin = &project.channels.get(channel)?.plugin;
        let buffer = Arc::clone(session.sample(&plugin.sample)?);
        let frames = buffer.frames();
        // (The frames its playhead is held to: those of its region.)
        let part = plugin.part.map_or((0, 0..frames), |(first, _)| {
            let (lo, hi) = sampler::regions(plugin).0;
            let at = |x: f32, up: bool| ((if up { (x * frames as f32).ceil() } else { (x * frames as f32).floor() }) as usize).min(frames);
            (usize::from(first), at(lo, false)..at(hi, true))
        });
        Some(Self { channel, revision: session.sample_revision(&plugin.sample), buffer, part })
    }

    /// The frames the clip plays of it.
    fn frames(&self) -> usize {
        self.part.1.len()
    }

    fn peaks(&self, ctx: &egui::Context, project: &Project, width: f32) -> Option<Arc<Vec<(f32, f32)>>> {
        let name = project.channels.get(self.channel)?.plugin.sample.as_str();
        let columns = (width.ceil() as usize).clamp(1, MAX_COLUMNS);
        // Each sample can occur at several speeds. Keep those resolutions separately
        // while sharing the scan across placements, trims, fades and reversals.
        let mut slot = DefaultHasher::new();
        (name, columns).hash(&mut slot);
        let slot = slot.finish() % WAVE_SLOTS;
        let id = egui::Id::unique("playlist.waveform").with(slot);
        Some(plots::kept_peaks(ctx, id, (name, self.revision), self.part.clone(), &self.buffer, columns))
    }
}

/// One placement of an automation clip. Hold its sampled trace only for this pass,
/// and only if the timeline asks for the line in the visible part of the lane.
struct Curve {
    id: ClipId,
    index: usize,
    origin: Tick,
    line: OnceCell<autocurve::Line>,
}

/// Owns what the clip lane of one track borrows for a pass: the clips' names and colours, the
/// audio clips' samples, the automation clips' curves (`autocurve::Line`) and the crossfades, with
/// the project they were read from. The lane borrows them through [`clips`](Self::clips),
/// [`line_of`](Self::line_of), [`hint_of`](Self::hint_of) and [`content`](Self::content).
pub(super) struct ClipLaneData<'a> {
    project: &'a Project,
    revision: u64,
    track: usize,
    shown: Vec<Shown>,
    lines: Vec<Curve>,
    /// The strip's tool: under the pencil an automation clip is drawn in.
    tool: Tool,
    /// Clip pairs (fading out, fading in) that cross over: the second starts inside the first,
    /// which fades out into it.
    crossings: Vec<(usize, usize)>,
}

impl ClipLaneData<'_> {
    /// The clips of the lane in the project's order, borrowed per call: a `ClipInfo` borrows the
    /// names this struct owns.
    pub(super) fn clips(&self) -> Vec<ClipInfo<'_>> {
        let project = self.project;
        self.shown
            .iter()
            .filter_map(|shown| {
                let clip = project.clips.get(shown.index)?;
                let audio = matches!(clip.source, ClipSource::Audio { .. });
                Some(ClipInfo {
                    id: ClipId(shown.index as u64),
                    track: TrackId(self.track as u64),
                    range: TimeRange::from_bounds(grid::at(clip.start), grid::at(clip.end())),
                    name: &shown.name,
                    enabled: shown.enabled,
                    // The whole sample under an audio clip: the lane's trim and slip stop at it. How far a
                    // reversed one goes is up to its sampler ([`reversed_edit`]).
                    source: shown.sample.as_ref().filter(|_| !clip.plays_backwards()).map(|sample| sample_range(project, clip, sample)),
                    handles: audio.then(|| {
                        let mut handles = ClipHandles::new(
                            gain_position(clip.audio.gain),
                            grid::tick(clip.audio.fade_in as f32),
                            grid::tick(clip.audio.fade_out.saturating_sub(clip.audio.fade_out_past) as f32),
                        );
                        handles.gain_origin = Some(clip.audio.gain);
                        handles
                    }),
                    custom: Some(shown.color),
                    ..Default::default()
                })
            })
            .collect()
    }

    pub(super) fn has_lines(&self) -> bool {
        !self.lines.is_empty()
    }

    fn curve(&self, clip: ClipId) -> Option<&Curve> {
        // by_track keeps project order, so these placement ids are increasing.
        let at = self.lines.binary_search_by_key(&clip, |curve| curve.id).ok()?;
        self.lines.get(at)
    }

    /// Interaction, drawing and accessibility can request the same curve in one pass.
    pub(super) fn line_of(&self, clip: ClipId) -> Option<ValueLineInfo<'_>> {
        let curve = self.curve(clip)?;
        let line = curve.line.get_or_init(|| autocurve::line(self.project, curve.index, &format!("playlist.clip{}.curve", clip.0), curve.origin));
        Some(line.info())
    }

    /// The hint of clip `clip` while the pointer is on it: under the pencil, how an automation
    /// clip's curve is drawn; on any other clip, what the strip's tool does to it.
    pub(super) fn hint_of(&self, clip: ClipId) -> Option<Label> {
        if self.tool == Tool::Draw && self.curve(clip).is_some() {
            return Some(Label::from(CURVE_HINT));
        }
        super::strip::TOOLS.iter().find(|(tool, ..)| *tool == self.tool).map(|(.., hint)| Label::from(*hint))
    }

    /// What the lane paints inside each clip, over the fill and under the name.
    pub(super) fn content(&self) -> ClipContent<'_> {
        ClipContent::new(move |cx, face, body, info| self.paint(cx, face, body, info))
    }

    /// Paints clip `info` inside its `body` (the part in view): the notes of a pattern clip at the
    /// pattern's length shifted by the clip's trim; the waveform, fade ramps and gain line of an
    /// audio clip; the X where it crosses over another; and a group's bracket along its foot.
    fn paint(&self, cx: &ContentPainterCx<'_>, face: &ClipFace, body: Rect, info: &ClipInfo<'_>) {
        let index = info.id.0 as usize;
        let Some(clip) = self.project.clips.get(index) else { return };
        let picture = face.picture;
        // The picture spans the whole clip, its start to its end, so this is the zoom.
        let ppt = picture.width() / clip.len.max(1) as f32;
        if !(ppt.is_finite() && ppt > 0.0) {
            return;
        }
        cx.clipped(body, |cx| {
            match clip.source {
                ClipSource::Pattern { index: pattern } if pattern < self.project.patterns.len() => {
                    let len = self.project.pattern_len(pattern);
                    // Keep the lowest and highest notes clear of the clip edge and title.
                    // Preserve the full time span so the miniature follows trims and zoom.
                    let inset = cx.stroke_width(StrokeWidth::Thick).min(picture.height().max(0.0) / 4.0);
                    let notes = picture.shrink2(vec2(0.0, inset));
                    let inner = Rect::from_min_size(pos2(notes.left() - clip.offset as f32 * ppt, notes.top()), vec2(len as f32 * ppt, notes.height()));
                    rack::mini_notes(cx, inner, self.project, self.revision, pattern, rack::NotePreview::Clip(index), cx.ink().gamma_multiply(0.85));
                }
                ClipSource::Audio { .. } => self.paint_audio(cx, face, index, clip, ppt),
                _ => {}
            }
            self.paint_crossings(cx, picture, index, clip, ppt);
            if clip.group != 0 {
                // A bracket along the foot, inside the picture by its own width: this clip moves with its group.
                let inset = cx.stroke_width(StrokeWidth::Medium);
                let (left, right) = (picture.left_bottom() + vec2(inset, -inset), picture.right_bottom() + vec2(-inset, -inset));
                let leg = vec2(0.0, picture.height() * BRACKET_LEG);
                cx.with_draw(|draw| {
                    let bracket = PaintShape::Path(vec![left - leg, left, right, right - leg]);
                    draw.stroke(&bracket, StrokeWidth::Medium, draw.role(|c| c.accent.indicator));
                });
            }
        });
    }

    /// An audio clip's sample at the length the clip plays it in song time, shifted by its trim;
    /// what each fade takes away, shaded under the ramp the level follows to where the lane's fade
    /// handle stands; and its gain line through the gain handle.
    fn paint_audio(&self, cx: &ContentPainterCx<'_>, face: &ClipFace, index: usize, clip: &Clip, ppt: f32) {
        let picture = face.picture;
        if let Some(sample) = self.shown.iter().find(|shown| shown.index == index).and_then(|shown| shown.sample.as_ref()) {
            let ticks = sample_ticks(self.project, clip, sample);
            // A reversed clip draws the sample as its sampler plays it: stretched, at its pitch, in
            // the order it plays it, and only what it plays (it can fall silent before its end).
            let channel = match clip.source {
                ClipSource::Audio { channel } => self.project.channels.iter().find(|c| c.id == channel),
                _ => None,
            };
            let looping = channel.filter(|_| clip.audio.reversed).and_then(|_| Looping::of(self.project, clip, &sample.buffer));
            let (ticks, drawn, mirrored, (lead, shown)) = match channel.filter(|_| clip.audio.reversed) {
                Some(ch) => {
                    // Its sampler as automation has it where its whole play starts, as its voice does.
                    let set = f64::from(clip.start) - clip.untrimmed().lead;
                    let (rate, time) =
                        (loopcraft_engine::clips::channel_rate_at(self.project, ch.id, set), loopcraft_engine::clips::sampler_pace(self.project, clip).1);
                    let (ticks, rate) = (played_ticks(self.project, f64::from(clip.start), clip, &sample.buffer) * time as f32, rate as f32);
                    let p = loopcraft_audio::plugin_at(self.project, ch.id, set).unwrap_or_else(|| ch.plugin.clone());
                    let reversing = p.get(sampler::REVERSE) >= 0.5;
                    let window = played_window(&p, clip, ticks, rate);
                    (ticks, ticks / rate.max(1e-6), !reversing, window.unwrap_or((0.0, 0.0)))
                }
                None => (ticks, ticks, clip.audio.reversed, (lead(clip, ticks), clip.len as f32)),
            };
            let inner = Rect::from_min_size(pos2(picture.left() - lead * ppt, picture.top()), vec2((drawn * ppt).max(1.0), picture.height()));
            // (One that starts past the end of the sample plays none of it, either way round. One
            // that goes round a loop can have had its first pass trimmed off.)
            if (looping.is_some() || ((clip.offset as f32) < ticks && shown > 0.0))
                && let Some(peaks) = sample.peaks(cx.painter.ctx(), self.project, inner.width())
            {
                if let Some(looping) = looping {
                    plots::waveform_along(cx, picture, &peaks, |x| looping.at(looping.along(self.project, f64::from(x / ppt))));
                } else {
                    let played = Rect::from_x_y_ranges(picture.left()..=picture.left() + shown * ppt, picture.y_range());
                    cx.clipped(played, |cx| plots::waveform_from(cx, inner, &peaks, mirrored));
                }
            }
        }
        let (audio, top, floor) = (clip.audio, picture.top(), picture.bottom());
        // The fade-in square's start edge and the fade-out square's end edge are where the fades end.
        let reach_in = face.handles.map_or(audio.fade_in as f32 * ppt, |squares| squares[1].left() - picture.left());
        // (A fade out can reach silence past the clip's end: it is drawn from there.)
        let past = audio.fade_out_past as f32 * ppt;
        let reach_out = face.handles.map_or(-(audio.fade_out as f32) * ppt, |squares| squares[2].right() - picture.right() - past);
        let ink = DataColor::from(cx.ink());
        cx.with_draw(|draw| {
            for (out, fade, corner, reach, shape) in
                [(false, audio.fade_in, picture.left(), reach_in, audio.curve_in), (true, audio.fade_out, picture.right() + past, reach_out, audio.curve_out)]
            {
                if fade == 0 || reach == 0.0 {
                    continue;
                }
                let ramp = fade_line(corner, reach, top, floor, shape, fade_span(clip, out));
                // What the fade takes away: the room between the clip's top and the ramp.
                let mut taken = ramp.clone();
                taken.push(pos2(corner, top));
                draw.fill(&PaintShape::Polygon(taken), draw.role(|c| c.surface.scrim));
                draw.stroke(&PaintShape::Path(ramp), StrokeWidth::Thin, ink);
            }
            if audio.gain != 0.0 {
                // A line across the clip, lower the quieter.
                let y = face.handles.map_or(top + picture.height() * gain_position(audio.gain), |squares| squares[0].center().y);
                draw.stroke(&PaintShape::Path(vec![pos2(picture.left(), y), pos2(picture.right(), y)]), StrokeWidth::Thin, draw.role(|c| c.accent.indicator));
            }
        });
    }

    /// The X of each crossfade clip `index` takes part in: where a clip fades out into the next of
    /// its sound, both fades are drawn again over the overlap. Each of the two paints it, so it shows
    /// whichever of them covers the other.
    fn paint_crossings(&self, cx: &ContentPainterCx<'_>, picture: Rect, index: usize, clip: &Clip, ppt: f32) {
        let x = |tick: u32| picture.left() + (tick as f32 - clip.start as f32) * ppt;
        for &(a, b) in self.crossings.iter().filter(|(a, b)| *a == index || *b == index) {
            let (Some(a), Some(b)) = (self.project.clips.get(a), self.project.clips.get(b)) else { continue };
            let overlap = Rect::from_min_max(pos2(x(b.start), picture.top()), pos2(x(a.end()), picture.bottom()));
            cx.clipped(overlap, |cx| {
                let ink = DataColor::from(cx.ink());
                let fades = [
                    (x(a.end()), -(a.audio.fade_out as f32), a.audio.curve_out, fade_span(a, true)),
                    (x(b.start), b.audio.fade_in as f32, b.audio.curve_in, fade_span(b, false)),
                ];
                cx.with_draw(|draw| {
                    for (corner, ticks, shape, span) in fades {
                        draw.stroke(&PaintShape::Path(fade_line(corner, ticks * ppt, picture.top(), picture.bottom(), shape, span)), StrokeWidth::Thin, ink);
                    }
                });
            });
        }
    }
}

/// Group the original clip indices once, keeping project order and stable clip IDs within each lane.
pub(super) fn by_track(project: &Project, tracks: usize) -> Vec<Vec<usize>> {
    let mut lanes = vec![Vec::new(); tracks];
    for (index, clip) in project.clips.iter().enumerate() {
        if let Some(lane) = lanes.get_mut(clip.track)
            && !clip.frozen_original()
        {
            lane.push(index);
        }
    }
    lanes
}

/// The lane data of `track`: one clip per shown clip of the track (a frozen track's originals
/// stay out of sight, and out of the pointer's way), named as `clip_name` names it with the gain
/// and "(frozen)" suffixes, in its own colour, faint when it or its track is muted; an audio clip
/// with its sample and its handles; an automation clip with its curve, from where the clip's
/// trim puts the curve's start on the song's axis.
pub(super) fn lane_data<'a>(session: &loopcraft_engine::Session, project: &'a Project, revision: u64, track: usize, indices: &[usize]) -> ClipLaneData<'a> {
    // A muted group mutes its tracks, unless a solo of the track holds.
    let track_muted = !project.track_audible(track);
    // A folded group's tracks show no clips.
    let indices = if super::tracks::in_sight(project, track) { indices } else { &[] };
    let (mut shown, mut lines) = (Vec::with_capacity(indices.len()), Vec::new());
    for &i in indices {
        let Some(clip) = project.clips.get(i) else { continue };
        let (mut name, color) = super::clip_name(project, &clip.source);
        if clip.audio.gain != 0.0 {
            name = format!("{name}  {:+.1} dB", clip.audio.gain);
        }
        if clip.audio.frozen != 0 {
            name = format!("{name}  (frozen)");
        }
        let sample = match clip.source {
            ClipSource::Audio { channel } => Sample::of(session, project, channel),
            _ => None,
        };
        if let ClipSource::Automation { index } = clip.source
            && index < project.automation.len()
        {
            lines.push(Curve { id: ClipId(i as u64), index, origin: curve_origin(clip), line: OnceCell::new() });
        }
        shown.push(Shown { index: i, name, color, enabled: !(clip.muted || track_muted), sample });
    }
    // A clip that fades out crosses into the next clip of its sound on its track that starts inside it and ends after it.
    let mut crossings = Vec::new();
    for a in shown.iter().filter_map(|s| Some((s.index, project.clips.get(s.index)?))).filter(|(_, a)| a.audio.fade_out > 0) {
        let follows = |b: &Clip| b.track == a.1.track && b.source == a.1.source && b.start > a.1.start && b.start < a.1.end() && b.end() > a.1.end();
        if let Some(b) = shown.iter().map(|s| s.index).find(|b| project.clips.get(*b).is_some_and(follows)) {
            crossings.push((a.0, b));
        }
    }
    let tool = session.view.arrange.tool;
    ClipLaneData { project, revision, track, shown, lines, tool, crossings }
}

/// Where automation clip `clip` puts its curve's start on the lane's axis: the clip's start less
/// its trim.
fn curve_origin(clip: &Clip) -> Tick {
    grid::at(clip.start) - grid::at(clip.offset)
}

/// Runs the commands of track `track`'s row event on its clips. It applies only what this pass's
/// row reported, so a second pass of a frame (which reports nothing) changes nothing.
///
/// - A gain handle's position becomes decibels, a double click on it 0 dB; a fade handle sets the
///   fade's length, an Alt-drag on it the fade's shape; each drag is one undo step. A press with no
///   move reports what the clip has, which changes nothing.
/// - A value-line edit of an automation clip goes to `autocurve::apply`; the point a click adds is
///   remembered, so the double click it starts takes it back.
/// - A double click opens a pattern in the piano roll, a sound in the audio editor, a curve in the
///   automation editor.
/// - A context request on a clip (its secondary click or its menu key) opens the clip menu, on a
///   curve's point or bend the point menu.
pub(super) fn events(
    app: &mut LoopcraftApp,
    project: &Project,
    event: &TrackEvent,
    track: usize,
    stretch_min: u32,
    rows: &[super::TimelineRow],
    ctx: &egui::Context,
) {
    // A clip that leaves its row takes the row's hold on the press with it, so the playlist
    // carries a move itself from its first motion. A drag that began and ended in one pass is
    // over by now: its row's report is applied where it was dropped.
    take_move(app, project, &event.clip, track, rows, ctx);
    if !event.clip.iter().any(|edit| edit.id().is_some() && edit.id() == app.playlist.taken) {
        // Follow the pointer across visible rows while the source lane keeps the press.
        // A group header or space off the stack leaves the clips on the last valid row.
        let destination = event.pointer.and_then(|at| rows.iter().find(|row| row.visible.y_range().contains(at.y))).map(|row| row.track);
        clip_edits(app, ctx, &event.clip, stretch_min, destination);
    }
    lay(app, event, track, ctx);
    let on_track = |id: ClipId| Some(id.0 as usize).filter(|i| project.clips.get(*i).is_some_and(|clip| clip.track == track));
    // Mute owns pointer presses as a cross-track sweep. Its remaining single-clip
    // picks are keyboard and accessibility activations, which have no pointer release.
    if app.session.view.arrange.tool == Tool::Mute
        && let Some(SelectionChange::Set(ids)) = &event.select
        && let [id] = ids.as_slice()
        && let Some(clip) = on_track(*id)
    {
        app.clip_command("playlist.muteClips", json!({"clips": [clip], "inSight": true}));
        return;
    }
    if let Some((id, edit)) = &event.handle
        && let Some(clip) = on_track(*id)
    {
        let pointer = ctx.input(|input| (input.pointer.press_origin(), input.pointer.latest_pos()));
        handle(app, clip, edit, pointer);
    }
    // The double click's second click may report a key added too: the click before it already added one, taken back here.
    let opened = event.open.and_then(on_track);
    if let Some(clip) = opened.and_then(|i| project.clips.get(i)) {
        let pointer = ctx.input(|input| input.pointer.press_origin().or_else(|| input.pointer.interact_pos()));
        let time = pointer.and_then(|pos| {
            let row = rows.iter().find(|row| row.track.0 as usize == track)?;
            Some(app.playlist.view.time_at(pos.x, row.lane_left))
        });
        open(app, project, clip, time);
    }
    let curve_opened = opened.is_some_and(|i| matches!(project.clips.get(i).map(|c| &c.source), Some(ClipSource::Automation { .. })));
    if let Some((LineOwner::Clip(id), edit)) = &event.line
        && let Some(clip) = on_track(*id)
        && let Some(c) = project.clips.get(clip)
        && let ClipSource::Automation { index } = c.source
    {
        // The point a click adds: the pencil's one-point stroke, or a key added.
        let added = match (edit, edit.value().or(edit.landed())) {
            (_, Some(ValueLineEdit::AddKey { at, .. })) => Some(*at),
            (EditEvent::Set { .. }, Some(ValueLineEdit::Stroke { points, .. })) => points.first().filter(|_| points.len() == 1).map(|(at, _)| *at),
            _ => None,
        };
        if !(curve_opened && added.is_some()) {
            // A gesture's steps share its merge key; a lone `Set` is its own step.
            let key = edit.id().map(|id| gesture::drag_key("curve", id)).unwrap_or_default();
            app.curves.added = autocurve::apply(app, index, edit, &key, curve_origin(c)).and_then(|drag| {
                let row = rows.iter().find(|row| row.track.0 as usize == track)?;
                let x = |tick: u32| row.lane_left + (tick as f32 - grid::app_tick(app.playlist.view.start)) * app.playlist.px_per_tick();
                let rect = row.visible.intersect(row.rect.with_min_x(x(c.start)).with_max_x(x(c.end())));
                Some(autocurve::AddedPoint { clip, rect, revision: app.session.revision, drag })
            });
        }
    } else if event.select.is_some() && opened.is_none() {
        // Any other click lets the added point be: only the click just before a double click takes it back.
        app.curves.added = None;
    }
    if let Some(change) = &event.select {
        let index = |id: &ClipId| Some(id.0 as usize).filter(|i| project.clips.get(*i).is_some());
        let mut picked = app.playlist.selected.clone();
        match change {
            SelectionChange::Set(ids) => {
                picked = ids.iter().filter_map(index).collect();
                // A click takes the pattern for the next placement. Starting a
                // move can select the same clip but keeps the current pencil.
                if matches!(app.session.view.arrange.tool, Tool::Draw | Tool::Paint)
                    && event.clip.is_empty()
                    && opened.is_none()
                    && let [clip] = picked.as_slice()
                    && let Some(ClipSource::Pattern { index }) = project.clips.get(*clip).map(|c| &c.source)
                {
                    app.playlist.source = None;
                    app.exec("pattern.select", json!({"pattern": index}));
                }
            }
            SelectionChange::Toggle(id) => {
                if let Some(i) = index(id) {
                    match picked.iter().position(|held| *held == i) {
                        Some(at) => drop(picked.remove(at)),
                        None => picked.push(i),
                    }
                }
            }
            SelectionChange::Clear => picked.clear(),
            _ => {}
        }
        // Shift toggles one member, even in a linked group. Expanding the group again here
        // would immediately put a deselected member back into the next edit.
        app.playlist.selected =
            if event.unlinked || matches!(change, SelectionChange::Toggle(_)) { picked } else { loopcraft_engine::workspace::grouped(project, picked, true) };
    }
    // A click on a clip's edge (the lane's edit point there) picks the clip, with its group, as a click on its body
    // does; with Shift the selection stays as it is (production's press on a clip, edges included).
    if let Some((point, shift)) = &event.edit_point
        && !*shift
        && let Some(i) = Some(point.clip.0 as usize).filter(|i| project.clips.get(*i).is_some())
        && !app.playlist.selected.contains(&i)
    {
        app.playlist.selected = loopcraft_engine::workspace::grouped(project, vec![i], true);
    }
    // A secondary drag can end over a clip and report its context. Only a click
    // opens that menu. The title arrow and keyboard requests have no pointer.
    if let Some((target, rect, pointer)) = &event.context
        && (pointer.is_none() || ctx.input(|input| input.pointer.button_clicked(egui::PointerButton::Secondary)))
    {
        let off_grid = ctx.input(|input| input.modifiers.alt);
        context(app, project, target, *rect, event.context_at, track, off_grid);
    }
}

/// Runs what the laying tools reported on track `track`, each press one undo step.
///
/// - Draw places the picker's choice where it pressed.
/// - Paint places it there too, then lays copies end to end, a copy's length apart, as far as its
///   drag reaches, back or forward; back over what is already laid it adds nothing.
/// - Delete and Mute belong to the cross-row sweeps in `pointers`. A single lane reports
///   the press before it knows whether it starts a stroke or ends as a click.
fn lay(app: &mut LoopcraftApp, event: &TrackEvent, track: usize, ctx: &egui::Context) {
    for (at, gesture) in &event.place {
        let key = gesture::drag_key("lay", *gesture);
        let at = super::ticks(*at);
        let painting = app.playlist.painting.filter(|painting| painting.gesture == *gesture);
        let Some(mut painting) = painting else {
            app.playlist.selected.clear();
            let laid = app.place_clip(track, at, Some(&key));
            if app.session.view.arrange.tool == Tool::Draw
                && let Some(clip) = laid
            {
                app.playlist.placed = gesture::Placement::begin(ctx, app.session.revision, *gesture, (clip, at));
            }
            let step = laid.and_then(|clip| app.session.project.clips.get(clip)).map(|clip| clip.len.max(1));
            let paints = app.session.view.arrange.tool == Tool::Paint;
            app.playlist.painting = step.filter(|_| paints).map(|step| super::Painting { gesture: *gesture, origin: at, step, last: 0 });
            continue;
        };
        let reached = (i64::from(at) - i64::from(painting.origin)).div_euclid(i64::from(painting.step));
        while painting.last != reached {
            painting.last += (reached - painting.last).signum();
            let start = i64::from(painting.origin) + painting.last * i64::from(painting.step);
            let Ok(start) = u32::try_from(start) else { continue };
            if !app.session.project.clips.iter().any(|clip| clip.track == track && clip.start == start) {
                app.place_clip(track, start, Some(&key));
            }
        }
        app.playlist.painting = Some(painting);
    }
}

/// Takes over the move of clips that track `track`'s row began ([`super::pointers::carry`]).
fn take_move(app: &mut LoopcraftApp, project: &Project, edits: &EditEvents<ClipEdit>, track: usize, rows: &[super::TimelineRow], ctx: &egui::Context) {
    // A Shift press on the body copies: the clip stays where it is.
    if app.playlist.held_drag.is_some() {
        return;
    }
    let taken = app.playlist.taken;
    let begun = edits.iter().find_map(|edit| match edit {
        EditEvent::Update { id, value: ClipEdit::Move { clips, .. }, .. } if Some(*id) != taken => Some((*id, clips)),
        _ => None,
    });
    let Some((id, ids)) = begun else { return };
    // The row's own report of this drag was applied already.
    if app.playlist.dragged.as_ref().is_some_and(|dragged| dragged.key == gesture::drag_key("clip", id)) {
        return;
    }
    let clips: Vec<usize> = ids.iter().map(|id| id.0 as usize).filter(|i| project.clips.get(*i).is_some()).collect();
    let (Some(origin), Some(row)) = (ctx.input(|input| input.pointer.press_origin()), rows.iter().find(|row| row.track.0 as usize == track)) else { return };
    let at = grid::app_tick(app.playlist.view.time_at(origin.x, row.lane_left));
    let under = |i: &&usize| project.clips.get(**i).is_some_and(|c| c.track == track && (c.start as f32..=c.end() as f32).contains(&at));
    let Some((clip, c)) = clips.iter().rev().find(under).and_then(|i| Some((*i, project.clips.get(*i)?))) else { return };
    let from = (c.start, c.track);
    let carried = super::Carried { clip, from, grab: at - c.start as f32, asked: Cell::new(from), left: RefCell::new(Arc::clone(&app.session.project)), clips };
    app.playlist.carried = gesture::Placement::carry(ctx, app.session.revision, id, "clip", origin, carried);
    if app.playlist.carried.is_some() {
        app.playlist.taken = Some(id);
    }
}

/// Applies the moves and edge trims a row reported as the steps of their gesture (one undo step
/// per gesture). An edit carries its shift since the press, so each step applies the part not
/// yet applied (`Playlist::dragged`). STR or Shift on either edge of an audio clip stretches what it plays.
fn clip_edits(app: &mut LoopcraftApp, ctx: &egui::Context, edits: &EditEvents<ClipEdit>, stretch_min: u32, destination: Option<TrackId>) {
    // On Escape the track returns its idle edit, which has no clip IDs. Undo only the
    // live movement of this press, and never use stale indices after a project change.
    if let Some(EditEvent::Cancel { id, reason: CancelReason::Escape, .. }) = edits.ended()
        && let Some(held) = &app.playlist.dragged
        && held.key == gesture::drag_key("clip", *id)
        && !held.moving.is_empty()
        && held.revision == app.session.revision
    {
        let params = json!({"clips": held.moving, "dstart": -held.ticks, "dtrack": -held.tracks, "inSight": true, "drag": held.key});
        app.clip_command("playlist.moveClips", params);
        app.playlist.dragged = None;
        return;
    }
    for (edit, key) in gesture::steps(edits, "clip") {
        if reversed_edit(app, ctx, &edit, key.as_deref()) {
            continue;
        }
        let (done_t, done_k, mut stretch_from) = match (&key, &app.playlist.dragged) {
            (Some(now), Some(held)) if now == &held.key => (held.ticks, held.tracks, held.stretch_from),
            _ => (0, 0, None),
        };
        let at = |t: Tick| grid::app_tick(t).round() as i64;
        let mut params = serde_json::Map::new();
        let mut moving = Vec::new();
        let (command, total) = match edit {
            ClipEdit::Move { clips, delta, origin_track, track_delta, .. } => {
                let k = match (destination, origin_track) {
                    (Some(to), Some(from)) => to.0 as i64 - from.0 as i64,
                    (None, Some(_)) if track_delta == 0 => done_k,
                    _ => i64::from(track_delta),
                };
                let d = at(delta);
                if d == done_t && k == done_k {
                    continue;
                }
                moving = clips.iter().map(|id| id.0 as usize).filter(|i| app.session.project.clips.get(*i).is_some()).collect();
                if moving.is_empty() {
                    continue;
                }
                params.insert("clips".into(), json!(moving));
                params.insert("dstart".into(), json!(d - done_t));
                params.insert("dtrack".into(), json!(k - done_k));
                // (Grouped clips on a folded group's tracks stay where they are.)
                params.insert("inSight".into(), json!(true));
                ("playlist.moveClips", (d, k))
            }
            ClipEdit::Trim { clip, edge, kind, delta, .. } => {
                let i = clip.0 as usize;
                let Some(c) = app.session.project.clips.get(i).cloned() else { continue };
                let d = at(delta);
                let by = d - done_t;
                if by == 0 {
                    continue;
                }
                params.insert("clip".into(), json!(i));
                let audio = matches!(c.source, ClipSource::Audio { .. });
                let command = if audio && kind == TrimKind::Stretch {
                    // Craft reports the total movement from the press. A speed limit can clamp
                    // the preview, so adding an increment to its length would move the origin.
                    let left = edge == ClipEdge::In;
                    let origin = *stretch_from.get_or_insert(c.len);
                    let target = if left { i64::from(origin).saturating_sub(d) } else { i64::from(origin).saturating_add(d) };
                    let least = stretch_min.min(origin).max(1);
                    params.insert("len".into(), json!(target.clamp(i64::from(least), i64::from(u32::MAX)) as u32));
                    params.insert("anchor_end".into(), json!(left));
                    "playlist.clipProps"
                } else if edge == ClipEdge::Out {
                    let len = i64::from(c.len) + by;
                    params.insert("len".into(), json!(len.clamp(1, i64::from(u32::MAX)) as u32));
                    "playlist.setClip"
                } else {
                    // The start gives up or takes back what the clip plays, which stays where it is.
                    let by = by.clamp(-i64::from(c.offset), i64::from(c.len) - 1);
                    params.insert("start".into(), json!((i64::from(c.start) + by) as u32));
                    params.insert("len".into(), json!((i64::from(c.len) - by) as u32));
                    params.insert("offset".into(), json!((i64::from(c.offset) + by) as u32));
                    "playlist.setClip"
                };
                (command, (d, 0))
            }
            ClipEdit::Slip { clip, delta } => {
                let i = clip.0 as usize;
                let Some(c) = app.session.project.clips.get(i) else { continue };
                // The lane clamps the source delta against the waveform as shown.
                let d = at(delta);
                let by = d - done_t;
                if by == 0 {
                    continue;
                }
                params.insert("clip".into(), json!(i));
                params.insert("offset".into(), json!((i64::from(c.offset) + by).clamp(0, i64::from(u32::MAX)) as u32));
                ("playlist.setClip", (d, 0))
            }
            _ => continue,
        };
        if let Some(key) = &key {
            params.insert("drag".into(), json!(key));
        }
        if let Some(result) = app.clip_command(command, Value::Object(params)) {
            // A group stops as a whole at the first or last track. Keep the distance
            // actually travelled, or reversing there moves the group back too early.
            let (ticks, tracks) = if !moving.is_empty() {
                (done_t.saturating_add(result["dstart"].as_i64().unwrap_or_default()), done_k.saturating_add(result["dtrack"].as_i64().unwrap_or_default()))
            } else {
                total
            };
            app.playlist.dragged = key.map(|key| ClipDrag { key, ticks, tracks, moving, revision: app.session.revision, stretch_from, reversed_from: None });
        }
    }
}

/// Applies a trim or a slip of a reversed clip, worked out from what it was at the press, so that a
/// drag out and back leaves it as it was, also off the grid. Whether `edit` was one.
fn reversed_edit(app: &mut LoopcraftApp, ctx: &egui::Context, edit: &ClipEdit, key: Option<&str>) -> bool {
    let (ClipEdit::Trim { clip, delta, .. } | ClipEdit::Slip { clip, delta }) = edit else { return false };
    let (index, come) = (clip.0 as usize, grid::app_tick(*delta).round() as i64);
    let Some(now) = app.session.project.clips.get(index).filter(|clip| clip.plays_backwards()) else { return false };
    let (origin, pointer) = ctx.input(|i| (i.pointer.press_origin(), i.pointer.latest_pos()));
    let spot = |pos: Option<Pos2>| pos.map(|pos| (pos.x, app.playlist.view.start));
    let held = app.playlist.dragged.as_ref().filter(|held| Some(held.key.as_str()) == key);
    let from = held.map_or_else(|| ReversedDrag { whole: now.clone(), done: 0, pressed: spot(origin), left: place(now) }, |held| held.reversed(now));
    let Some(cut) = reversed_cut(&app.session, &from.whole, edit, come.saturating_sub(from.done)) else { return false };
    let cut = if from.pressed.is_some() && from.pressed == spot(pointer) { from.whole.clone() } else { cut };
    if cut != *now {
        let mut params = json!({"clip": index, "start": cut.start, "len": cut.len, "offset": cut.offset, "untrimmed": cut.audio.untrimmed});
        if let Some(key) = key {
            params["drag"] = json!(key);
        }
        if app.clip_command("playlist.setClip", params).is_none() {
            return true;
        }
    }
    let left = place(&app.session.project.clips[index]);
    app.playlist.dragged = key.map(|key| ClipDrag {
        key: key.into(),
        ticks: come,
        tracks: 0,
        moving: Vec::new(),
        revision: app.session.revision,
        stretch_from: None,
        reversed_from: Some(ReversedDrag { left, ..from }),
    });
    true
}

impl ClipDrag {
    /// What this drag's next step is worked out from: the clip `now`, and no longer the one at the
    /// press, once another command placed it elsewhere.
    fn reversed(&self, now: &Clip) -> ReversedDrag {
        match &self.reversed_from {
            Some(from) if from.left == place(now) => ReversedDrag { whole: placed(now, place(&from.whole)), ..from.clone() },
            _ => ReversedDrag { whole: now.clone(), done: self.ticks, pressed: None, left: place(now) },
        }
    }
}

fn place(clip: &Clip) -> ClipPlace {
    (clip.start, clip.len, clip.offset, clip.audio.untrimmed)
}

fn placed(clip: &Clip, (start, len, offset, untrimmed): ClipPlace) -> Clip {
    let mut clip = Clip { start, len, offset, ..clip.clone() };
    clip.audio.untrimmed = untrimmed;
    clip
}

/// What a trim or a slip of `by` ticks makes of the reversed clip `whole`; `None` for any other edit.
fn reversed_cut(session: &loopcraft_engine::Session, whole: &Clip, edit: &ClipEdit, by: i64) -> Option<Clip> {
    let moved = |from: u32| i64::from(from).saturating_add(by).clamp(0, i64::from(u32::MAX)) as u32;
    match edit {
        ClipEdit::Trim { kind: TrimKind::Stretch, .. } => None,
        ClipEdit::Trim { .. } | ClipEdit::Slip { .. } if by == 0 => Some(whole.clone()),
        ClipEdit::Trim { edge: ClipEdge::In, .. } => Some(session.trim_start(whole, moved(whole.start), 1)),
        ClipEdit::Trim { .. } => Some(session.trim_end(whole, moved(whole.end()), 1)),
        ClipEdit::Slip { .. } => Some(session.slide_reversed(whole, by.saturating_neg())),
        _ => None,
    }
}

/// Applies one handle edit of clip `clip` as `playlist.clipProps` steps, each with its gesture's merge key.
/// `pointer` is where the press began and where the pointer is now, if it is known.
fn handle(app: &mut LoopcraftApp, clip: usize, edit: &EditEvent<ClipHandleEdit>, pointer: (Option<Pos2>, Option<Pos2>)) {
    // The times under them, so a playlist that scrolled along with the drag counts too.
    let view = app.playlist.view;
    let (press, now) = (pointer.0.map(|at| view.time_at(at.x, 0.0)), pointer.1.map(|at| view.time_at(at.x, 0.0)));
    for (step, drag) in gesture::steps(&EditEvents::from(edit.clone()), "clipHandle") {
        // What the clip has now, after the steps before this one.
        let Some((audio, len)) = app.session.project.clips.get(clip).map(|c| (c.audio, c.len)) else { return };
        let mut params = json!({"clip": clip});
        if let Some(drag) = &drag {
            params["drag"] = json!(drag);
        }
        match step {
            ClipHandleEdit::GainDrag { origin, points, .. } if points.is_finite() => {
                // Keep the press value even when the line is pinned to the top or bottom of the clip.
                let gain = (((origin - points * GAIN_PER_POINT) * 10.0).round() / 10.0).clamp(CLIP_GAIN_DB.0, CLIP_GAIN_DB.1);
                if gain == audio.gain {
                    continue;
                }
                params["gain"] = json!(gain);
            }
            ClipHandleEdit::GainReset => {
                if audio.gain == 0.0 {
                    continue;
                }
                params["gain"] = json!(0.0);
            }
            ClipHandleEdit::FadeLength { edge, length, .. } => {
                // The handle of a fade out that reaches silence past the clip's end stands where the
                // fade begins: moved, it leaves that end where it is. (With none of the fade in
                // the clip, before or after, the fade is a new one, and ends at the clip's end.)
                // It is the fade the drag found: taken to the clip's end and back, it is that one again,
                // whatever other command ran meanwhile.
                let held = app.playlist.fade_drag.take().filter(|(key, ..)| drag.as_ref() == Some(key));
                let (began, from) = held.map_or((audio, press), |(_, began, from)| (began, from));
                app.playlist.fade_drag = drag.map(|key| (key, began, from));
                let back = from.zip(now).is_some_and(|(from, now)| now.seconds() <= from.seconds() + grid::tick(0.5).seconds());
                let inside = |audio: &AudioProps| audio.fade_out.saturating_sub(audio.fade_out_past);
                let (param, now, past) = match edge {
                    ClipEdge::In => ("fade_in", audio.fade_in, 0),
                    _ => ("fade_out", inside(&audio), if inside(&began) > 0 { began.fade_out_past } else { 0 }),
                };
                let length = grid::app_tick(length).round().clamp(0.0, u32::MAX as f32) as u32;
                // A fade that began before the clip has its handle pinned at the clip's start: with
                // the pointer back where the press began (or before it), it is the fade the drag
                // found again, from where it began.
                if edge != ClipEdge::In && inside(&began) > len && (back || length >= len) {
                    if (audio.fade_out, audio.fade_out_past) == (began.fade_out, began.fade_out_past) {
                        continue;
                    }
                    params["fade_out"] = json!(began.fade_out);
                    params["fade_out_past"] = json!(began.fade_out_past);
                    app.clip_command("playlist.clipProps", params);
                    continue;
                }
                if length == now {
                    continue;
                }
                params[param] = json!(length);
                if past > 0 && length > 0 {
                    params[param] = json!(length.saturating_add(past));
                    params["fade_out_past"] = json!(past);
                }
            }
            ClipHandleEdit::FadeBend { edge, bend, .. } => {
                let (param, now) = if edge == ClipEdge::In { ("curve_in", audio.curve_in) } else { ("curve_out", audio.curve_out) };
                let shape = bent(bend);
                if shape == now {
                    continue;
                }
                params[param] = json!(shape);
            }
            _ => continue,
        }
        app.clip_command("playlist.clipProps", params);
    }
    if matches!(edit, EditEvent::Commit { .. } | EditEvent::Cancel { .. }) {
        app.playlist.fade_drag = None;
    }
}

/// A double click on clip `clip`: a pattern opens in its editor ([`super::open_pattern`]); a sound
/// opens in the audio editor; a curve opens in the automation editor, and the point its first click
/// added goes again.
fn open(app: &mut LoopcraftApp, project: &Project, clip: &Clip, time: Option<Tick>) {
    match clip.source {
        ClipSource::Pattern { index } => {
            // The pattern starts before the visible clip when its left edge was trimmed.
            let at = if loopcraft_engine::prefs::piano_roll_at_click() {
                let within = time.map(grid::app_floor).unwrap_or(clip.start).saturating_sub(clip.start);
                let source = clip.offset.saturating_add(within).min(loopcraft_project::MAX_TICK);
                let bar = project.bar_ticks().max(1);
                source / bar * bar
            } else {
                0
            };
            super::open_pattern(app, project, index, Some(at));
        }
        ClipSource::Audio { channel } => {
            if let Some(at) = project.channels.iter().position(|ch| ch.id == channel) {
                app.exec("audio.edit", json!({"channel": at}));
            }
        }
        ClipSource::Automation { index } => {
            app.exec("automation.edit", json!({"automation": index}));
        }
    }
}

/// Opens the menu a context request on track `track` asks for, hung from `rect`: on a clip's body
/// or edge (its secondary click, or its menu key) the clip menu, opened at the grid line nearest
/// the time the lane reports for the request (`at`; at the playhead for a request with no
/// pointer); on a key of an automation clip's curve the menu of that point, and on a bend's handle
/// no menu: the stretch is straightened.
fn context(app: &mut LoopcraftApp, project: &Project, target: &ContextTarget, rect: Rect, at: Option<Tick>, track: usize, off_grid: bool) {
    let owner = |line: &LineOwner| match line {
        LineOwner::Clip(id) => Some(id.0 as usize),
        _ => None,
    };
    let (clip, point) = match target {
        ContextTarget::Clip(id) | ContextTarget::Edge { clip: id, .. } => (id.0 as usize, None),
        ContextTarget::Key { line, at, .. } => {
            let Some(clip) = owner(line) else { return };
            let Some(c) = project.clips.get(clip) else { return };
            let ClipSource::Automation { index } = c.source else { return };
            (clip, point_at(project, c, index, *at).map(|point| (index, point)))
        }
        ContextTarget::Bend { line, segment, .. } => {
            let Some(clip) = owner(line) else { return };
            let Some(ClipSource::Automation { index }) = project.clips.get(clip).map(|c| c.source.clone()) else { return };
            // A right-click on a bend's handle straightens its stretch, as in the automation editor; it opens no menu.
            if project.clips.get(clip).is_some_and(|c| c.track == track) {
                autocurve::straighten(app, index, *segment);
            }
            return;
        }
        _ => return,
    };
    if project.clips.get(clip).is_none_or(|c| c.track != track) {
        return;
    }
    let tick = at.map_or(app.transport.tick as f32, |at| {
        // Alt opens the clip menu and temporarily disables snapping. Slice here
        // keeps that exact tick when Alt comes up before the command is chosen.
        if off_grid {
            return super::ticks(at) as f32;
        }
        let snap = app.session.view.arrange.snap.unwrap_or(app.session.view.snap);
        super::nearest_line(&project.bars(), snap, app.playlist.px_per_tick(), grid::app_tick(at).max(0.0)) as f32
    });
    (app.playlist.clip_menu, app.curves.menu) = (Some(ClipMenuAt { clip, at: grid::tick(tick), rect }), point);
}

/// The point of automation clip `automation` that `clip` shows at time `at` on the lane's axis, or
/// the nearest.
fn point_at(project: &Project, clip: &Clip, automation: usize, at: Tick) -> Option<usize> {
    let from_start = grid::app_tick(at) - grid::app_tick(curve_origin(clip));
    let points = &project.automation.get(automation)?.points;
    points.iter().enumerate().min_by(|(_, a), (_, b)| (a.tick as f32 - from_start).abs().total_cmp(&(b.tick as f32 - from_start).abs())).map(|(i, _)| i)
}

/// The clip menu of clip `clip`, opened at time `at` on the lane's axis, as the body of the menu the host shows
/// (`playlist.menu.<item>`, an audio clip's submenus `playlist.menu.gain` and
/// `playlist.menu.fadeCurve`); with a point of an automation curve picked, that point's menu
/// (`playlist.point.<item>`).
///
/// Mute and duplicate take the whole selection when the clip is part of it, else the clip; Slice
/// cuts where the menu was opened when that is inside the clip, else at the playhead; Group makes
/// the selection one group and Ungroup lets the clip leave its group; the takes show for a clip of
/// a loop recording; the tools that ask for numbers open their dialog on what the clip has.
pub(super) fn menu(app: &mut LoopcraftApp, ui: &mut Ui, project: &Project, clip: usize, at: Tick) {
    if let Some((automation, index)) = app.curves.menu {
        return autocurve::point_menu(app, ui, POINT_MENU, automation, index);
    }
    let Some(c) = project.clips.get(clip) else { return };
    let tick = grid::app_tick(at).round().clamp(0.0, u32::MAX as f32) as u32;
    let group = if app.playlist.selected.contains(&clip) { app.playlist.selected.clone() } else { vec![clip] };
    let playhead = app.transport.tick as u32;
    let mut action: Option<(&str, Value)> = None;
    // A tool that asks for numbers first: its dialog, and what it opens on.
    let mut dialog: Option<(&str, Value)> = None;
    let mut alike = false;
    let item = |ui: &mut Ui, id: &str, label: &str, enabled: bool| {
        MenuItem::new(label.to_owned()).automation_key(format!("{MENU}.{id}")).enabled(enabled).show(ui).ran
    };
    if item(ui, "mute", if c.muted { "Unmute" } else { "Mute" }, true) {
        action = Some(("playlist.muteClips", json!({"clips": group, "muted": !c.muted, "inSight": true})));
    }
    if item(ui, "duplicate", "Duplicate", true) {
        action = Some(("playlist.duplicateClips", json!({"clips": group, "inSight": true})));
    }
    let cut = [tick, playhead].into_iter().find(|at| *at > c.start && *at < c.end());
    if item(ui, "slice", if cut == Some(tick) { "Slice here" } else { "Slice at the playhead" }, cut.is_some()) {
        action = Some(("playlist.sliceClip", json!({"clip": clip, "tick": cut})));
    }
    if item(ui, "quantize", "Quantize start times", true) {
        action = Some((super::QUANTIZE, json!({"clips":group,"zoom":app.playlist.px_per_tick()})));
    }
    if let ClipSource::Pattern { index } = c.source
        && c.audio.frozen == 0
        && project.patterns.len() > 1
    {
        for (id, label, preserve) in [("replace", "Replace with full pattern", false), ("preserve", "Replace pattern and keep trim", true)] {
            Menu::submenu_row_keyed(ui, label, format!("{MENU}.{id}"), true, None, |ui, _| {
                for (pattern, pat) in project.patterns.iter().enumerate() {
                    if item(ui, &format!("pattern{pattern}"), &pat.name, pattern != index) {
                        action = Some(("playlist.setClip", json!({"clip":clip,"pattern":pattern,"preserveTrim":preserve})));
                    }
                }
            });
        }
    }
    if item(ui, "split", "Split selected at the playhead", true) {
        action = Some(("playlist.split", json!({"clips": group, "tick": playhead, "inSight": true})));
    }
    // Copy the pattern, sampler channel or automation curve for this placement alone.
    // A frozen track's audio stands for clips and cannot be made unique.
    if item(ui, "unique", "Make unique", c.audio.frozen == 0) {
        action = Some(("playlist.makeUnique", json!({"clip": clip})));
    }
    if item(ui, "group", "Group", group.len() > 1) {
        action = Some(("playlist.group", json!({"clips": group, "inSight": true})));
    }
    if item(ui, "ungroup", "Ungroup", c.group != 0) {
        action = Some(("playlist.ungroup", json!({"clips": [clip], "inSight": true})));
    }
    if !matches!(c.source, ClipSource::Automation { .. }) && item(ui, "consolidate", "Consolidate selected clips to audio…", true) {
        dialog = Some(("consolidate", json!({"clips": group, "effects": true})));
    }
    if let ClipSource::Audio { channel } = c.source {
        Divider::horizontal().show(ui);
        let audio = c.audio;
        // The takes of one loop recording lie over each other in one group, all muted but one.
        let lies_over = |other: &Clip| other.group == c.group && other.track == c.track && other.start < c.end() && c.start < other.end();
        if c.group != 0 && project.clips.iter().filter(|other| lies_over(other)).count() > 1 {
            for (id, label, enabled, step) in
                [("useTake", "Use this take", c.muted, 0), ("nextTake", "Use next take", true, 1), ("previousTake", "Use previous take", true, -1)]
            {
                if item(ui, id, label, enabled) {
                    action = Some(("playlist.useTake", json!({"clip": clip, "step": step})));
                }
            }
            if item(ui, "deleteOtherTakes", "Delete other takes", true) {
                action = Some(("playlist.deleteOtherTakes", json!({"clip": clip})));
            }
            Divider::horizontal().show(ui);
        }
        if item(ui, "edit", "Edit sample…", true) {
            action = Some(("audio.edit", json!({"channel": project.channels.iter().position(|ch| ch.id == channel)})));
        }
        if item(ui, "reverse", if audio.reversed { "Play forwards" } else { "Reverse" }, true) {
            action = Some(("playlist.clipProps", json!({"clip": clip, "reversed": !audio.reversed})));
        }
        Menu::submenu_row_keyed(ui, "Gain".to_owned(), format!("{MENU}.gain"), true, None, |ui, _| {
            for db in CLIP_GAINS {
                if item(ui, &format!("gain{db}"), &format!("{db:+} dB"), audio.gain != db) {
                    action = Some(("playlist.clipProps", json!({"clip": clip, "gain": db})));
                }
            }
        });
        if item(ui, "removeFades", "Remove fades", audio.fade_in > 0 || audio.fade_out > 0) {
            action = Some(("playlist.clipProps", json!({"clip": clip, "fade_in": 0, "fade_out": 0})));
        }
        Menu::submenu_row_keyed(ui, "Fade curve".to_owned(), format!("{MENU}.fadeCurve"), true, None, |ui, _| {
            for (shape, label) in FadeCurve::ALL.into_iter().zip(["Straight", "Equal power", "S-curve"]) {
                if item(ui, &format!("curve{shape:?}"), label, (audio.curve_in, audio.curve_out) != (shape, shape)) {
                    action = Some(("playlist.clipProps", json!({"clip": clip, "curve_in": shape, "curve_out": shape})));
                }
            }
        });
        if item(ui, "crossfade", "Crossfade", true) {
            action = Some(("playlist.crossfade", super::crossing(&group)));
        }
        Divider::horizontal().show(ui);
        if item(ui, "pitch", "Pitch and stretch…", true) {
            dialog = Some((
                "clipPitch",
                json!({"clip": clip, "transpose": audio.transpose, "fine": audio.fine, "stretch": audio.stretch, "keep_length": audio.keep_length}),
            ));
        }
        if item(ui, "fitBars", "Fit to bars…", true) {
            let bar = project.bars().at(c.start).len.max(1);
            dialog = Some(("fitBars", json!({"clip": clip, "bars": (c.len as f32 / bar as f32).round().max(1.0)})));
        }
        if item(ui, "resetStretch", "Reset stretch", audio.stretched()) {
            action = Some(("playlist.clipProps", json!({"clip": clip, "reset_stretch": true})));
        }
        if MenuItem::new("Stretch mode: Resample (change pitch)").check(audio.resample).automation_key(format!("{MENU}.resample")).show(ui).ran {
            action = Some(("playlist.clipProps", json!({"clip": clip, "resample": !audio.resample})));
        }
        if item(ui, "chop", "Chop at transients…", !audio.reversed) {
            dialog = Some(("chopClip", json!({"clip": clip})));
        }
        if item(ui, "chopMarkers", "Chop at markers", !app.session.marker_cuts(c).is_empty()) {
            action = Some(("playlist.chopMarkers", json!({"clip": clip})));
        }
        if item(ui, "stripSilence", "Strip silence…", !audio.reversed) {
            dialog = Some(("stripSilence", json!({"clip": clip})));
        }
    }
    if let ClipSource::Automation { index } = c.source {
        Divider::horizontal().show(ui);
        if item(ui, "mergeAutomation", "Merge selected clips", group.len() > 1) {
            action = Some(("playlist.mergeAutomation", json!({"clips":group,"inSight":true})));
        }
        if item(ui, "editCurve", "Edit curve…", true) {
            action = Some(("automation.edit", json!({"automation": index})));
        }
        if item(ui, "properties", "Properties and LFO…", true) {
            action = Some(("automation.props", json!({"automation": index})));
        }
    }
    Divider::horizontal().show(ui);
    for (id, label, command) in
        [("selectStacked", "Select stacked clips", "playlist.selectStacked"), ("selectOverlapping", "Select overlapping clips", "playlist.selectOverlapping")]
    {
        if item(ui, id, label, true) {
            action = Some((command, json!({})));
        }
    }
    if item(ui, "selectSource", "Select all of this source", true) {
        alike = true;
    }
    if let Some((command, params)) = action
        && app.clip_command(command, params).is_some()
        && matches!(command, "playlist.selectStacked" | "playlist.selectOverlapping")
    {
        // Subsequent editing keys operate on the new selection even when the pointer
        // has already moved away from the menu.
        app.playlist.focus_selection = true;
    }
    if let Some((tool, given)) = dialog {
        crate::pianotools::open(app, tool, &given);
    }
    if alike {
        let alike = |other: &Clip| other.source == c.source && super::tracks::in_sight(project, other.track);
        app.playlist.selected = project.clips.iter().enumerate().filter(|(_, other)| alike(other)).map(|(i, _)| i).collect();
    }
}

/// The gain handle's 0 to 1 position for a gain in decibels: 0 dB and louder at the top, the
/// [`GAIN_FLOOR`] and quieter at the foot. Used only for display.
fn gain_position(db: f32) -> f32 {
    if db.is_finite() { (db / GAIN_FLOOR).clamp(0.0, 1.0) } else { 0.0 }
}

/// The shape an Alt-drag on a fade handle gives the fade: up past [`BEND`] equal power, down past
/// it an S, between a straight line.
fn bent(bend: f32) -> FadeCurve {
    if bend > BEND {
        FadeCurve::EqualPower
    } else if bend < -BEND {
        FadeCurve::SCurve
    } else {
        FadeCurve::Linear
    }
}

/// The ticks of song what `clip` plays of `sample` takes as it plays it.
fn sample_ticks(project: &Project, clip: &Clip, sample: &Sample) -> f32 {
    let seconds = sample.frames() as f32 / sample.buffer.sample_rate.max(1) as f32;
    let ticks = seconds * project.tempo * PPQ as f32 / 60.0 / clip.audio.speed() as f32;
    if ticks.is_finite() { ticks.max(0.0) } else { 0.0 }
}

/// The ticks of song `buf` takes as a reversed `clip` plays it: at the song's tempo at song tick
/// `at`, where its whole play starts, as automation sets it, which the renderer counts its offset at.
fn played_ticks(project: &Project, at: f64, clip: &Clip, buf: &AudioBuffer) -> f32 {
    let seconds = buf.frames() as f64 / f64::from(buf.sample_rate.max(1));
    let ticks = seconds / tick_secs(project, at) / clip.audio.speed();
    if ticks.is_finite() { ticks.max(0.0) as f32 } else { 0.0 }
}

/// The seconds the song's tick at `tick` lasts: before the song, as long as its first.
fn tick_secs(project: &Project, tick: f64) -> f64 {
    let tick = tick.max(0.0);
    (loopcraft_audio::song_secs(project, tick + 1.0) - loopcraft_audio::song_secs(project, tick)).max(1e-12)
}

/// The song's seconds at `tick`, as the renderer times a reversed clip's whole play: what lies
/// before the song at its opening tempo.
fn song_secs(project: &Project, tick: f64) -> f64 {
    loopcraft_audio::song_secs(project, tick.max(0.0)) + tick.min(0.0) * tick_secs(project, 0.0)
}

/// [`reversed_window`] of `clip` as the sampler `p` plays it, from where its random start puts it:
/// the part of its whole play that a trimmed one keeps.
fn played_window(p: &loopcraft_project::Plugin, clip: &Clip, ticks: f32, rate: f32) -> Option<(f32, f32)> {
    // (A sampler that plays part of its file is drawn as that part alone: its region is all there is.)
    let region = if p.part.is_some() { (0.0, 1.0) } else { sampler::regions(p).0 };
    let ahead = loopcraft_engine::clips::start_drawn(p) as f32 * (region.1 - region.0) * ticks;
    let whole = clip.untrimmed().from_clip();
    let (before, shown) = reversed_window(clip.offset as f32 + ahead, whole.len as f32, ticks, region, rate, p.get(sampler::REVERSE) >= 0.5)?;
    let shown = (shown - whole.lead as f32).min(clip.len as f32);
    (shown > 0.0).then_some((before + whole.lead as f32, shown))
}

/// Where a reversed clip `len` ticks long at `offset` draws its sample, `ticks` long as its
/// sampler plays it (stretched copy and all), of which the sampler plays the `region` (fractions)
/// at `rate` ticks of sample a tick: how far before the clip's start the sample, drawn at that
/// rate, begins, and for how many ticks from the clip's start it plays the region before falling
/// silent. `None` when it plays none of it. The sample is drawn mirrored, but a `reversing`
/// sampler counts the offset from its region's end, so the clip plays it forwards, as drawn.
fn reversed_window(offset: f32, len: f32, ticks: f32, region: (f32, f32), rate: f32, reversing: bool) -> Option<(f32, f32)> {
    let (lo, hi) = (region.0.clamp(0.0, 1.0) * ticks, region.1.clamp(0.0, 1.0) * ticks);
    let rate = if rate.is_finite() && rate > 0.0 { rate } else { 1.0 };
    // It plays from where its length reaches in the region (or the region ends) back to its offset.
    let top = (offset + len * rate).min(hi - lo);
    let lead = if reversing { hi - top } else { ticks - lo - top };
    (top > offset).then_some((lead / rate, (top - offset) / rate))
}

/// How a reversed clip that comes to its sampler's loop goes round it, in ticks of its sample as
/// the sampler plays it (as [`reversed_window`] counts them) from where the sampler starts.
struct Looping {
    /// Where in the region the clip starts, and how many of those ticks it plays in one of song.
    top: f64,
    rate: f64,
    /// The loop, and what each pass is shorter by where its ends cross over.
    from: f64,
    to: f64,
    cross: f64,
    bounce: bool,
    /// The region and the whole sample, and whether the sampler starts from the region's end.
    region: (f64, f64),
    ticks: f64,
    reversing: bool,
    /// The song tick the clip starts at, how long before that its whole play starts, and the
    /// seconds a tick lasts there.
    start: f64,
    lead: f64,
    tick_secs: f64,
}

impl Looping {
    /// How `clip`, playing `buf`, goes round its sampler's loop, the sampler as automation has it
    /// where the clip starts; `None` when the clip does not come to the loop (it falls silent, or
    /// ends, before), or its sampler moves its pitch as it plays (where it is in the loop then
    /// depends on how far its pitch has moved). A trimmed clip goes round as the whole play it is
    /// a part of does.
    fn of(project: &Project, clip: &Clip, buf: &AudioBuffer) -> Option<Self> {
        let ClipSource::Audio { channel } = clip.source else { return None };
        // Its voice has the settings, and the tempo, its whole play starts with.
        let set = f64::from(clip.start) - clip.untrimmed().lead;
        let whole = clip.untrimmed().from_clip();
        let p = loopcraft_audio::plugin_at(project, channel, set)?;
        if loopcraft_audio::pitch_moves(&p) {
            return None;
        }
        let round = loopcraft_engine::clips::sampler_loop(project, clip, buf)?;
        let (rate, time) = (loopcraft_engine::clips::channel_rate_at(project, channel, set), loopcraft_engine::clips::sampler_pace(project, clip).1);
        let ticks = f64::from(played_ticks(project, set, clip, buf)) * time;
        let ((lo, hi), _) = sampler::regions(&p);
        let (lo, hi) = (f64::from(lo) * ticks, f64::from(hi) * ticks);
        let reversing = p.get(sampler::REVERSE) >= 0.5;
        let (from, to) = (round.from * ticks, round.to * ticks);
        let (from, to) = if reversing { (hi - to, hi - from) } else { (from - lo, to - lo) };
        let offset = f64::from(clip.offset) + loopcraft_engine::clips::start_drawn(&p) * (hi - lo);
        let top = (offset + whole.len * rate).min(hi - lo);
        let (start, lead, tick_secs) = (f64::from(clip.start), whole.lead, tick_secs(project, set));
        // It reads on at the tempo where it starts while the song's tempo moves: its length, in those
        // ticks. (Extended past its whole play, it plays on to the clip's end.)
        let end = (set + whole.len).max(f64::from(clip.end()));
        let span = (song_secs(project, end) - song_secs(project, set)) / tick_secs;
        let reached = rate > 0.0 && from >= offset - 1e-6 && from < top && (top - from) / rate < span - 1e-6;
        let cross = round.cross * ticks;
        reached.then_some(Self { top, rate, from, to, cross, bounce: round.bounce, region: (lo, hi), ticks, reversing, start, lead, tick_secs })
    }

    /// How many ticks at the tempo where the clip's whole play starts its voice has played `tick`
    /// ticks of song after the clip's start, the song's tempo moving as automation moves it: what
    /// [`Looping::at`] counts.
    fn along(&self, project: &Project, tick: f64) -> f64 {
        (song_secs(project, self.start + tick) - song_secs(project, self.start - self.lead)) / self.tick_secs
    }

    /// Where in the sample (0 to 1) the clip is `tick` ticks after its start, and at what level it
    /// plays that: two places while the ends of the loop cross over, as the voice mixes them.
    /// `None` once it is silent: a loop that goes on above where the clip started ends it there,
    /// as it does the voice.
    fn at(&self, tick: f64) -> Option<[(f32, f32); 2]> {
        let back = self.top - tick * self.rate;
        let over = self.from - back;
        let at = if over <= 0.0 {
            back
        } else if self.bounce {
            let len = self.to - self.from;
            let into = over % (2.0 * len);
            if self.to > self.top + 1e-6 && over >= self.top - self.from {
                return None;
            }
            self.from + into.min(2.0 * len - into)
        } else {
            let top = self.to - self.cross;
            if top > self.top + 1e-6 {
                return None;
            }
            top - over % (top - self.from)
        };
        let part = |at: f64| {
            let at = if self.reversing { self.region.1 - at } else { self.region.0 + at };
            (at / self.ticks).clamp(0.0, 1.0) as f32
        };
        // How far into the crossfade it is: there the other end of the loop comes up at equal power.
        let into = self.from + self.cross - at;
        let (up, down) = if self.cross > 0.0 && into > 0.0 { ((into / self.cross).min(1.0) * std::f64::consts::FRAC_PI_2).sin_cos() } else { (0.0, 1.0) };
        Some([(part(at), down as f32), (part(self.to - into), up as f32)])
    }
}

#[cfg(test)]
mod reversed_tests {
    use std::sync::Arc;

    use loopcraft_dsp::AudioBuffer;
    use loopcraft_engine::Session;
    use loopcraft_project::{AudioProps, Clip, ClipSource, Plugin, PluginKind, Untrimmed, sampler};
    use serde_json::json;

    use super::{Looping, lead, played_window, reversed_window};

    /// Two seconds of a sample whose level says where in it one is (0.1 to 0.5), as a reversed
    /// clip of six seconds at 60 BPM whose sampler is set so.
    fn looped(set: &[(usize, f32)], props: serde_json::Value) -> Session {
        let mut s = Session::default();
        let ramp = (0..19_200).map(|i| 0.1 + 0.4 * i as f32 / 19_200.0).collect();
        s.add_sample("ramp", AudioBuffer { sample_rate: 9600, channels: vec![ramp] });
        let made = s.execute("channel.add", &json!({"kind": "sampler", "sample": "ramp"})).unwrap();
        let i = made["channel"].as_u64().unwrap_or(s.project.channels.len() as u64 - 1) as usize;
        let project = Arc::make_mut(&mut s.project);
        project.tempo = 60.0;
        assert!(set.iter().all(|(p, v)| project.channels[i].plugin.set(*p, *v)));
        s.execute("playlist.addClip", &json!({"audio": i, "track": 0, "start": 0, "len": 576})).unwrap();
        let mut params = props;
        (params["clip"], params["reversed"]) = (json!(0), json!(true));
        s.execute("playlist.clipProps", &params).unwrap();
        s
    }

    #[test]
    fn a_reversed_clip_round_its_loop_is_drawn_where_it_plays() {
        use sampler::{CROSSFADE, END, LOOP, LOOP_END, LOOP_START, PITCH, REVERSE, START};
        let half = [(LOOP, 1.0), (LOOP_START, 0.0), (LOOP_END, 0.5)];
        let inner = [(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.75)];
        let bounce = [(LOOP, 2.0), (LOOP_START, 0.25), (LOOP_END, 0.75)];
        let cases = [
            // The region itself, round and round; a loop inside it; and one that goes to and fro.
            ([&half[..], &[(END, 0.5)]].concat(), json!({})),
            (half.to_vec(), json!({})),
            (inner.to_vec(), json!({})),
            (bounce.to_vec(), json!({})),
            ([&inner[..], &[(CROSSFADE, 200.0)]].concat(), json!({})),
            ([&inner[..], &[(START, 0.125), (REVERSE, 1.0)]].concat(), json!({})),
            ([&bounce[..], &[(REVERSE, 1.0), (PITCH, 7.0)]].concat(), json!({})),
            (inner.to_vec(), json!({"transpose": 12})),
        ];
        for (set, props) in cases {
            let s = looped(&set, props);
            drawn_as_played(&s, &format!("{set:?}"));
        }
    }

    /// Holds `target` at `units` from the song's start to past clip 0 of `s`, with a curve placed
    /// as clip 1.
    fn automate(s: &mut Session, target: loopcraft_project::Target, units: f32) {
        use loopcraft_project::{AutoPoint, AutomationClip};
        let level = s.project.automation_scale(&target).unwrap().level(units);
        let project = Arc::make_mut(&mut s.project);
        project.automation.push(AutomationClip { target, points: vec![AutoPoint::at(0, level), AutoPoint::at(1152, level)], ..AutomationClip::default() });
        let source = ClipSource::Automation { index: project.automation.len() - 1 };
        project.clips.push(Clip { track: 1, start: 0, len: 1152, offset: 0, source, muted: false, group: 0, audio: Default::default() });
    }

    #[test]
    fn a_reversed_clip_round_its_loop_is_drawn_where_it_plays_at_an_automated_tempo() {
        use sampler::{LOOP, LOOP_END, LOOP_START};
        // Stored at 60 BPM, played at 120: the loop starts twice as many ticks into the sample.
        let mut s = looped(&[(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.75)], json!({}));
        Arc::make_mut(&mut s.project).clips[0].offset = 72;
        automate(&mut s, loopcraft_project::Target::Tempo, 120.0);
        drawn_as_played(&s, "at 120 BPM");
    }

    #[test]
    fn a_reversed_clip_is_drawn_round_the_loop_its_automation_plays() {
        use sampler::{LOOP, LOOP_END, LOOP_START};
        // Stored, the loop is under two frames; automation stretches it to half the sample.
        let mut s = looped(&[(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.25003)], json!({}));
        let channel = s.project.channels.iter().find(|c| c.plugin.kind == PluginKind::Sampler).unwrap().id;
        automate(&mut s, loopcraft_project::Target::ChannelParam { channel, param: LOOP_END }, 0.75);
        drawn_as_played(&s, "an automated loop end");
        Arc::make_mut(&mut s.project).clips[1].muted = true;
        assert!(Looping::of(&s.project, &s.project.clips[0], s.sample("ramp").unwrap()).is_none(), "too short to play");
    }

    /// Checks that the ramp sample of the reversed clip 0 of `s` (576 ticks), round its loop, is
    /// drawn at each tick at the level it is heard there.
    fn drawn_as_played(s: &Session, what: &str) {
        let clip = &s.project.clips[0];
        let buf = s.sample("ramp").unwrap();
        let looping = Looping::of(&s.project, clip, buf).expect("it comes to the loop");
        let out = loopcraft_audio::render_offline(s.project.clone(), s.bank(), 9600, loopcraft_audio::PlayMode::Song, 0.0);
        let frame = |tick: f64| (loopcraft_audio::song_secs(&s.project, tick) * 9600.0) as usize;
        let played = |tick: f64| f64::from(out.channels[0].get(frame(tick)).copied().unwrap_or_default());
        let start = f64::from(clip.start);
        let level = |tick: f64| {
            let heard = looping.at(looping.along(&s.project, tick - start))?;
            Some(heard.iter().map(|(part, gain)| f64::from(gain * (0.1 + 0.4 * part))).sum::<f64>())
        };
        let scale = played(start + 20.0) / level(start + 20.0).unwrap();
        // Away from where it starts over (there the voice smooths the step).
        let smooth = |tick: f64| {
            let near = [-1.0, 0.0, 1.0].map(|by| level(tick + by).unwrap_or_default());
            near.iter().all(|x| (x - near[1]).abs() < 0.02)
        };
        let end = clip.end().min(570);
        let ticks: Vec<f64> = (clip.start + 4..end).map(f64::from).filter(|tick| smooth(*tick)).collect();
        assert!(ticks.len() * 2 > (end - clip.start) as usize, "{what}: {}", ticks.len());
        for tick in ticks {
            let drawn = level(tick).unwrap_or_default() * scale;
            assert!((played(tick) - drawn).abs() < 0.01 * scale, "{what} at {tick}: plays {}, drawn {drawn}", played(tick));
        }
    }

    /// How many columns of its waveform the playlist draws in clip 0 of `s`.
    fn columns_drawn(mut s: Session) -> usize {
        s.view.browser = false;
        let rig = crate::rig::Rig::with(s, 1.0 / 60.0);
        let clip = rig.rect("playlist.clip.0");
        let upright =
            |shape: &egui::Shape| matches!(shape, egui::Shape::LineSegment { points: [a, b], .. } if a.x == b.x && clip.contains(*a) && clip.contains(*b));
        rig.painted().iter().filter(|painted| upright(&painted.shape)).count()
    }

    #[test]
    fn a_reversed_clip_trimmed_past_its_first_pass_is_drawn_round_its_loop() {
        use sampler::{LOOP, LOOP_END, LOOP_START};
        // Its first pass lasts 144 ticks: what is left of it plays the later ones. Moved to the
        // song's start, its whole play starts before the song, timed at its opening tempo.
        for moved in [false, true] {
            let mut s = looped(&[(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.75)], json!({}));
            let trimmed = s.trim_start(&s.project.clips[0].clone(), 192, 1);
            assert!(trimmed.audio.untrimmed.is_some());
            Arc::make_mut(&mut s.project).clips[0] = Clip { start: if moved { 0 } else { trimmed.start }, ..trimmed };
            drawn_as_played(&s, &format!("trimmed, moved to the start: {moved}"));
            assert!(columns_drawn(s) > 10);
        }
    }

    #[test]
    fn a_reversed_clip_extended_past_its_whole_play_is_drawn_round_its_loop() {
        use sampler::{LOOP, LOOP_END, LOOP_START};
        // Its whole play stays 96 ticks long, to keep where it starts in the sample: its voice
        // comes to the loop at its end and goes on round it to the clip's new end.
        let mut s = looped(&[(LOOP, 1.0), (LOOP_START, 0.0), (LOOP_END, 0.5)], json!({}));
        Arc::make_mut(&mut s.project).clips[0].len = 96;
        s.execute("playlist.setClip", &json!({"clip": 0, "len": 384})).unwrap();
        assert!(s.project.clips[0].audio.untrimmed.is_some_and(|whole| whole.len < 384.0));
        drawn_as_played(&s, "extended");
    }

    #[test]
    fn a_reversed_clip_is_drawn_round_its_loop_at_its_automated_channel_pitch() {
        use sampler::{LOOP, LOOP_END, LOOP_START};
        // An octave up throughout, it comes to the loop in half the ticks.
        let mut s = looped(&[(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.75)], json!({}));
        let channel = s.project.channels.iter().find(|c| c.plugin.kind == PluginKind::Sampler).unwrap().id;
        automate(&mut s, loopcraft_project::Target::ChannelPitch { channel }, 12.0);
        drawn_as_played(&s, "an automated channel pitch");
    }

    #[test]
    fn a_reversed_clip_is_drawn_round_a_loop_a_slower_tempo_lets_it_reach() {
        use loopcraft_project::{AutoPoint, AutomationClip, CurveMode, Target};
        use sampler::{LOOP, LOOP_END, LOOP_START};
        // Two seconds of sample in 192 ticks at 60 BPM: at 30 BPM from tick 48 on, it comes to its loop at tick 120.
        let mut s = looped(&[(LOOP, 1.0), (LOOP_START, 0.0), (LOOP_END, 0.5)], json!({}));
        Arc::make_mut(&mut s.project).clips[0].len = 192;
        assert!(Looping::of(&s.project, &s.project.clips[0], s.sample("ramp").unwrap()).is_none(), "at one tempo it never comes to the loop");
        let scale = s.project.automation_scale(&Target::Tempo).unwrap();
        let points = vec![
            AutoPoint { mode: CurveMode::Hold, ..AutoPoint::at(0, scale.level(60.0)) },
            AutoPoint::at(48, scale.level(30.0)),
            AutoPoint::at(192, scale.level(30.0)),
        ];
        let project = Arc::make_mut(&mut s.project);
        project.automation.push(AutomationClip { target: Target::Tempo, points, ..AutomationClip::default() });
        let source = ClipSource::Automation { index: 0 };
        project.clips.push(Clip { track: 1, start: 0, len: 192, offset: 0, source, muted: false, group: 0, audio: Default::default() });
        drawn_as_played(&s, "slowed down");
    }

    #[test]
    fn a_reversed_clip_is_drawn_round_a_loop_its_automated_region_reaches() {
        use sampler::{END, LOOP, LOOP_END, LOOP_START};
        // Stored, the region ends before the clip's offset; automation has it reach the whole sample.
        let set = [(END, 0.25), (LOOP, 1.0), (LOOP_START, 0.5), (LOOP_END, 0.75)];
        let automated = |muted: bool| {
            let mut s = looped(&set, json!({}));
            Arc::make_mut(&mut s.project).clips[0].offset = 60;
            let channel = s.project.channels.iter().find(|c| c.plugin.kind == PluginKind::Sampler).unwrap().id;
            automate(&mut s, loopcraft_project::Target::ChannelParam { channel, param: END }, 1.0);
            Arc::make_mut(&mut s.project).clips[1].muted = muted;
            s
        };
        drawn_as_played(&automated(false), "an automated region end");
        let (drawn, silent) = (columns_drawn(automated(false)), columns_drawn(automated(true)));
        assert!(drawn > 10 && silent * 4 < drawn, "{drawn} columns drawn, {silent} with the curve muted");
    }

    #[test]
    fn both_sides_of_a_loop_crossfade_are_drawn_as_they_are_heard() {
        use sampler::{CROSSFADE, LOOP, LOOP_END, LOOP_START, REVERSE};
        let inner = [(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.75), (CROSSFADE, 200.0)];
        for reverse in [0.0, 1.0] {
            let mut s = looped(&[&inner[..], &[(REVERSE, reverse)]].concat(), json!({}));
            let render = |s: &Session| loopcraft_audio::render_offline(s.project.clone(), s.bank(), 9600, loopcraft_audio::PlayMode::Song, 0.0);
            let looping = |s: &Session| Looping::of(&s.project, &s.project.clips[0], s.sample("ramp").unwrap()).expect("it comes to the loop");
            let start = looping(&s).at(20.0).unwrap()[0].0;
            let scale = render(&s).channels[0][2000] / (0.1 + 0.4 * start);
            // Sound only in the end of the loop that comes up under the other: past the first pass it is heard in the crossfade alone.
            let around = if reverse > 0.0 { 0.3 } else { 0.7 };
            let sound = (0..19_200).map(|i| if (i as f32 / 19_200.0 - around).abs() < 0.02 { 0.5 } else { 0.0 }).collect();
            s.add_sample("ramp", AudioBuffer { sample_rate: 9600, channels: vec![sound] });
            let (looping, out) = (looping(&s), render(&s));
            let peaks = crate::plots::peak_columns(s.sample("ramp").unwrap(), (0, 0..19_200), 1920);
            let drawn = |tick: f32| crate::plots::heard_peak(&peaks, looping.at(f64::from(tick))?).map(|(_, high)| high * scale);
            let mut loud = 0;
            for tick in 200..570 {
                let near = [-1.0, 0.0, 1.0].map(|by| drawn(tick as f32 + by).unwrap_or_default());
                if near.iter().any(|x| (x - near[1]).abs() > 0.1 * scale) {
                    continue; // The edge of the sound.
                }
                let played = out.channels[0][tick * 100];
                assert!((played - near[1]).abs() < 0.03 * scale, "reverse {reverse} at {tick}: plays {played}, drawn {}", near[1]);
                loud += usize::from(near[1] > 0.1 * scale);
            }
            assert!(loud > 5, "reverse {reverse}: the sound comes up on later passes: {loud}");
        }
    }

    #[test]
    fn the_columns_of_a_short_sample_reach_its_end() {
        // Sound in the last quarter of 1,000 frames alone, at a width that is no divisor of them.
        let sound = (0..1000).map(|i| if i >= 750 { 0.5 } else { 0.0 }).collect();
        let buf = AudioBuffer { sample_rate: 9600, channels: vec![sound] };
        for columns in [600, 999, 1000, 1700] {
            let peaks = crate::plots::peak_columns(&buf, (0, 0..1000), columns);
            assert_eq!(peaks.len(), columns);
            for (i, (_, high)) in peaks.iter().enumerate() {
                let at = i as f32 / columns as f32;
                assert!((*high > 0.0) == (at >= 0.75) || (at - 0.75).abs() < 0.003, "column {i} of {columns}: {high}");
            }
        }
        assert!(crate::plots::peak_columns(&AudioBuffer { sample_rate: 9600, channels: vec![Vec::new()] }, (0, 0..0), 10).is_empty());
    }

    #[test]
    fn a_reversed_clip_whose_sampler_moves_its_pitch_is_not_drawn_round_its_loop() {
        use sampler::{LFO_PITCH, LFO_RATE, LOOP, LOOP_END, LOOP_START, PITCH_DECAY, PITCH_ENV};
        // Where it is in its loop depends on how its pitch has moved, which the drawing does not follow.
        for moving in [[(PITCH_ENV, 12.0), (PITCH_DECAY, 1.0)], [(LFO_PITCH, 2.0), (LFO_RATE, 1.0)]] {
            let s = looped(&[&[(LOOP, 1.0), (LOOP_START, 0.25), (LOOP_END, 0.75)][..], &moving[..]].concat(), json!({}));
            assert!(Looping::of(&s.project, &s.project.clips[0], s.sample("ramp").unwrap()).is_none(), "{moving:?}");
        }
    }

    #[test]
    fn a_loop_that_a_reversed_clip_starts_inside_ends_it_as_it_ends_the_voice() {
        // The clip starts halfway in, and the loop goes on to the end of the sample.
        for mode in [1.0, 2.0] {
            let mut s = looped(&[(sampler::LOOP, mode), (sampler::LOOP_START, 0.25), (sampler::LOOP_END, 1.0)], json!({}));
            Arc::make_mut(&mut s.project).clips[0].len = 96;
            let looping = Looping::of(&s.project, &s.project.clips[0], s.sample("ramp").unwrap()).expect("it comes to the loop");
            let out = loopcraft_audio::render_offline(s.project.clone(), s.bank(), 9600, loopcraft_audio::PlayMode::Song, 0.0);
            for tick in [10, 40, 55, 80] {
                let played = out.channels[0].get(tick * 100).is_some_and(|x| x.abs() > 0.01);
                assert_eq!(looping.at(tick as f64).is_some(), played, "mode {mode} at {tick}");
            }
        }
    }

    #[test]
    fn a_reversed_clip_round_its_loop_has_no_blank_tail() {
        let mut session = looped(&[(sampler::END, 0.5), (sampler::LOOP, 1.0), (sampler::LOOP_END, 0.5)], json!({}));
        session.view.browser = false;
        let rig = crate::rig::Rig::with(session, 1.0 / 60.0);
        let clip = rig.rect("playlist.clip.0");
        let columns = |from: f32, to: f32| {
            let (from, to) = (clip.left() + clip.width() * from, clip.left() + clip.width() * to);
            let upright = |shape: &egui::Shape| matches!(shape, egui::Shape::LineSegment { points: [a, b], .. } if a.x == b.x && a.x > from && a.x < to && clip.contains(*a) && clip.contains(*b));
            rig.painted().iter().filter(|painted| upright(&painted.shape)).count()
        };
        let (first, tail) = (columns(0.0, 0.16), columns(0.5, 0.66));
        assert!(first > 10 && tail + 2 >= first, "{first} columns in its first pass, {tail} in as much of its tail");
    }

    #[test]
    fn a_fade_out_handle_moves_a_fade_that_ends_past_the_clip_by_its_start_alone() {
        let mut session = looped(&[], json!({"fade_out": 384, "curve_out": "linear"}));
        // Cut in the sound (two of its six seconds), the sounding part fades on past its end.
        session.execute("playlist.sliceClip", &json!({"clip": 0, "tick": 48})).unwrap();
        let part = session.project.clips.iter().position(|c| c.audio.fade_out_past > 0).unwrap();
        session.view.browser = false;
        // A fade that begins inside the part.
        let past = session.project.clips[part].audio.fade_out_past;
        Arc::make_mut(&mut session.project).clips[part].audio.fade_out = past + 48;
        let mut rig = crate::rig::Rig::with(session, 1.0 / 60.0);
        rig.run("playlist.zoomSelection", json!({"clips": [part]}));
        rig.frames(3);
        let before = rig.app().session.project.clips[part].clone();
        let per_tick = rig.rect(&format!("playlist.clip.{part}")).width() / before.len as f32;
        let handle = rig.rect(&format!("playlist.clip.{part}.fadeOut")).center();
        let right = rig.rect(&format!("playlist.clip.{part}")).right();
        // Out and back: the clip is as it was.
        rig.send("ui.pointer_down", json!({"x": handle.x, "y": handle.y}));
        for by in [30.0, 0.0] {
            rig.send("ui.move", json!({"x": handle.x - by * per_tick, "y": handle.y}));
            let audio = rig.app().session.project.clips[part].audio;
            let further = audio.fade_out - audio.fade_out_past - 48;
            assert!((further > 10) == (by > 0.0) && further < 60 && audio.fade_out_past == past, "moved {by}: {audio:?}");
        }
        // To the clip's end, where no fade is left, and back in the same drag: the fade it found.
        rig.send("ui.move", json!({"x": handle.x + 60.0 * per_tick, "y": handle.y}));
        let audio = rig.app().session.project.clips[part].audio;
        assert_eq!((audio.fade_out, audio.fade_out_past), (0, 0));
        // Another edit meanwhile (from a script, say) ends the undo step, not the drag.
        let steps = rig.app().session.history().0.len();
        rig.run("channel.step", json!({"channel": 0, "step": 0}));
        assert_eq!(rig.app().session.history().0.len(), steps + 1);
        // (Past the lane's edge the playlist scrolls along: back is as far from the clip's end as before.)
        let back = handle.x + rig.rect(&format!("playlist.clip.{part}")).right() - right;
        rig.send("ui.move", json!({"x": back, "y": handle.y}));
        assert!(rig.app().playlist.fade_drag.is_some());
        rig.send("ui.pointer_up", json!({"x": back, "y": handle.y}));
        assert!(rig.app().playlist.fade_drag.is_none(), "let go with the drag");
        // (It scrolls by a part of a tick too, so the length can come back a tick off.)
        let audio = rig.app().session.project.clips[part].audio;
        assert!(audio.fade_out.abs_diff(before.audio.fade_out) <= 1, "{audio:?}");
        assert_eq!(loopcraft_project::AudioProps { fade_out: before.audio.fade_out, ..audio }, before.audio);
        // Taken off the end, no fade is left.
        let handle = rig.rect(&format!("playlist.clip.{part}.fadeOut")).center();
        rig.drag(handle, handle + egui::vec2(200.0 * per_tick, 0.0));
        let audio = rig.app().session.project.clips[part].audio;
        assert_eq!((audio.fade_out, audio.fade_out_past), (0, 0));
    }

    #[test]
    fn a_fade_out_handle_taken_back_puts_back_a_fade_that_began_before_the_part() {
        let mut session = looped(&[], json!({"fade_out": 576, "curve_out": "linear"}));
        // Cut in the sound (two of its six seconds): the sounding tail's fade began before it and ends past it.
        session.execute("playlist.sliceClip", &json!({"clip": 0, "tick": 48})).unwrap();
        let part = session.project.clips.iter().position(|c| c.start == 48 && c.audio.fade_out_past > 0).unwrap();
        let before = session.project.clips[part].clone();
        assert!(before.audio.fade_out - before.audio.fade_out_past > before.len, "{before:?}");
        session.view.browser = false;
        let mut rig = crate::rig::Rig::with(session, 1.0 / 60.0);
        rig.run("playlist.zoomSelection", json!({"clips": [part]}));
        rig.frames(3);
        let per_tick = rig.rect(&format!("playlist.clip.{part}")).width() / before.len as f32;
        let handle = rig.rect(&format!("playlist.clip.{part}.fadeOut")).center();
        rig.send("ui.pointer_down", json!({"x": handle.x, "y": handle.y}));
        rig.send("ui.move", json!({"x": handle.x + 30.0 * per_tick, "y": handle.y}));
        let audio = rig.app().session.project.clips[part].audio;
        assert!(audio.fade_out < before.audio.fade_out && audio.fade_out_past == before.audio.fade_out_past, "moved: {audio:?}");
        // Back where it started, and on before the clip's start: the fade it found, level at the start and all.
        for x in [handle.x, handle.x - 20.0 * per_tick] {
            rig.send("ui.move", json!({"x": x, "y": handle.y}));
            assert_eq!(rig.app().session.project.clips[part].audio, before.audio, "at {x}");
        }
        rig.send("ui.pointer_up", json!({"x": handle.x, "y": handle.y}));
        assert_eq!(rig.app().session.project.clips[part].audio, before.audio);
    }

    #[test]
    fn a_reversed_clip_is_drawn_from_where_the_random_start_puts_it() {
        let mut p = Plugin::new(PluginKind::Sampler);
        let clip =
            |offset, len| Clip { track: 0, start: 0, len, offset, source: ClipSource::Audio { channel: 0 }, muted: false, group: 0, audio: Default::default() };
        assert_eq!(played_window(&p, &clip(0, 1152), 768.0, 1.0), Some((0.0, 768.0)));
        assert!(p.set(sampler::RANDOM_START, 0.5));
        // It starts 48 of the sample's 768 ticks in, so it reaches the sample's end as much sooner.
        let shown = played_window(&p, &clip(0, 1152), 768.0, 1.0).unwrap_or_default().1;
        assert!((shown - 720.0).abs() < 0.5, "{shown}");
        // The silent part a cut leaves after that draws nothing.
        assert_eq!(played_window(&p, &clip(720, 432), 768.0, 1.0), None);
    }

    #[test]
    fn a_trimmed_reversed_clip_is_drawn_where_it_was() {
        let p = Plugin::new(PluginKind::Sampler);
        let clip = |lead, len| {
            let audio = AudioProps { reversed: true, untrimmed: Some(Untrimmed { lead, len: 384.0 }), ..Default::default() };
            Clip { track: 0, start: 0, len, offset: 0, source: ClipSource::Audio { channel: 0 }, muted: false, group: 0, audio }
        };
        let part = |lead, len| played_window(&p, &clip(lead, len), 768.0, 2.0);
        // Two times as fast the whole plays the sample in its 384 ticks.
        assert_eq!(part(0.0, 384), Some((0.0, 384.0)));
        assert_eq!(part(96.0, 288), Some((96.0, 288.0)));
        assert_eq!(part(96.0, 192), Some((96.0, 192.0)));
        // Grown past the sample's start it is silent there, and past that it draws nothing.
        assert_eq!(part(96.0, 480), Some((96.0, 288.0)));
        assert_eq!(part(384.0, 96), None);
        // One that starts first plays on from there, but from no further up than its sample's end.
        assert_eq!(part(-96.0, 480), Some((0.0, 384.0)));
        assert_eq!([-96.0, 0.0, 96.0].map(|before| lead(&clip(before, 96), 384.0)), [0.0, 0.0, 96.0]);
    }

    #[test]
    fn a_reversed_clip_shows_only_what_its_sampler_region_plays() {
        // A 192-tick sample whose sampler plays its first half: a 192-tick reversed clip plays
        // the half from its end back, then is silent.
        let half = (0.0, 0.5);
        let (lead, shown) = reversed_window(0.0, 192.0, 192.0, half, 1.0, false).unwrap_or_default();
        assert!(shown < 192.0 && lead > 0.0, "the silence stays blank and the second half out of sight: {lead} {shown}");
        // Cut at 144, the tail lies past the region: it draws nothing.
        assert_eq!(reversed_window(144.0, 48.0, 192.0, half, 1.0, false), None);
        // With the whole sample, the window is the clip's own.
        let whole = (0.0, 1.0);
        assert_eq!(reversed_window(0.0, 192.0, 192.0, whole, 1.0, false), Some((0.0, 192.0)));
    }

    #[test]
    fn a_reversed_clip_shows_its_sample_as_its_sampler_plays_it() {
        let whole = (0.0, 1.0);
        // A sampler that stretches the 192-tick sample to 384 ticks: sliced at 192, the first
        // slice (offset 192) shows the mirrored copy's first half, the loud end, and the second
        // slice (offset 0) its quiet half.
        assert_eq!(reversed_window(192.0, 192.0, 384.0, whole, 1.0, false), Some((0.0, 192.0)));
        assert_eq!(reversed_window(0.0, 192.0, 384.0, whole, 1.0, false), Some((192.0, 192.0)));
        // An octave up, a 192-tick clip plays the whole sample in its first 96 ticks.
        assert_eq!(reversed_window(0.0, 192.0, 192.0, whole, 2.0, false), Some((0.0, 96.0)));
        // Sliced at 96, the tail plays nothing.
        assert_eq!(reversed_window(192.0, 96.0, 192.0, whole, 2.0, false), None);
        // A reversing sampler plays it forwards from its start: drawn unmirrored, the slice
        // that keeps the clip's end (offset 0) shows the second half, the loud one.
        assert_eq!(reversed_window(96.0, 96.0, 192.0, whole, 1.0, true), Some((0.0, 96.0)));
        assert_eq!(reversed_window(0.0, 96.0, 192.0, whole, 1.0, true), Some((96.0, 96.0)));
    }
}

/// How far the sample `ticks` long begins before `clip` does: its trim; reversed, it plays what it
/// shows forwards from the far end back, so the mirrored sample lies with the end of that part at
/// the clip's start.
fn lead(clip: &Clip, ticks: f32) -> f32 {
    let whole = clip.untrimmed().from_clip();
    if clip.audio.reversed { ticks - (clip.offset as f32 + whole.len as f32).min(ticks) + whole.lead as f32 } else { clip.offset as f32 }
}

/// The whole sample under `clip`, on the song's axis.
fn sample_range(project: &Project, clip: &Clip, sample: &Sample) -> TimeRange {
    let ticks = sample_ticks(project, clip, sample);
    let start = clip.start as f32 - lead(clip, ticks);
    TimeRange::from_bounds(grid::tick(start), grid::tick(start + ticks))
}

/// The line a fade's level follows: from nothing at the clip's `corner` (at `floor`) to full
/// level `reach` points into the clip (at `top`), shaped as the fade is. `span` is where in the
/// whole fade the clip's own starts and how much of it that is ([`fade_span`]).
fn fade_line(corner: f32, reach: f32, top: f32, floor: f32, shape: FadeCurve, (from, part): (f64, f64)) -> Vec<Pos2> {
    let steps = if shape == FadeCurve::Linear { 1 } else { FADE_STEPS };
    let at = |step: usize| step as f32 / steps as f32;
    let level = |step: usize| shape.level(from + part * f64::from(at(step))) as f32;
    (0..=steps).map(|step| pos2(corner + reach * at(step), floor + (top - floor) * level(step))).collect()
}

/// Where in the whole fade the fade in (or, with `out`, out) of `clip` starts at its edge, and
/// how much of the whole fade it is: a fade a marker cut left a part runs on from where it was.
fn fade_span(clip: &Clip, out: bool) -> (f64, f64) {
    let slice = clip.audio.marker_slice.unwrap_or_default();
    let (fade, cut) = if out { (clip.audio.fade_out, slice.fade_out) } else { (clip.audio.fade_in, slice.fade_in) };
    if !cut.inherited(fade) {
        return (0.0, 1.0);
    }
    let whole = f64::from(cut.len);
    (f64::from(cut.trimmed) / whole, f64::from(fade) / whole)
}

#[test]
fn a_fade_a_marker_cut_left_is_drawn_on_from_where_it_was_at_the_cut() {
    use loopcraft_project::{MarkerSlice, SliceFade};

    let shape = FadeCurve::EqualPower;
    // A 96-tick fade, drawn whole: halfway through it is at its middle step.
    let whole = fade_line(0.0, 96.0, 0.0, 80.0, shape, (0.0, 1.0));
    let mut clip = Clip { track: 0, start: 0, len: 48, offset: 0, source: ClipSource::Audio { channel: 0 }, muted: false, group: 0, audio: Default::default() };
    (clip.audio.fade_in, clip.audio.fade_out) = (48, 48);
    assert_eq!(fade_span(&clip, false), (0.0, 1.0), "a fade of its own starts at its edge");
    // Each half the cut left plays its 48 ticks from where the whole fade was at the cut.
    let cut = SliceFade { kept: 48, len: 96, trimmed: 48, delayed: true };
    clip.audio.marker_slice = Some(MarkerSlice { before: 48, after: 48, fade_in: cut, fade_out: cut, ..Default::default() });
    for out in [false, true] {
        let part = fade_line(0.0, 48.0, 0.0, 80.0, shape, fade_span(&clip, out));
        assert!((part[0].y - whole[FADE_STEPS / 2].y).abs() < 1e-4, "{out}: {} {}", part[0].y, whole[FADE_STEPS / 2].y);
        assert!((part[FADE_STEPS].y - whole[FADE_STEPS].y).abs() < 1e-4);
    }
    // One set on the part since is its own again.
    clip.audio.fade_in = 24;
    assert_eq!(fade_span(&clip, false), (0.0, 1.0));
}

/// Chop at markers cuts a clip of a marked sample at its markers, and is not offered for one of an unmarked sample.
#[test]
fn the_clip_menu_chops_at_the_markers_of_a_marked_sample_only() {
    use loopcraft_engine::Session;

    let mut session = Session::default();
    let audio = || AudioBuffer { sample_rate: 8000, channels: vec![vec![0.5; 16_000]] };
    session.add_marked_sample("marked.wav", audio(), vec![2000, 6000, 12_000]);
    session.add_sample("plain.wav", audio());
    for (track, sample) in [(0, "marked.wav"), (1, "plain.wav")] {
        let channel = session.execute("channel.add", &json!({"kind": "sampler", "sample": sample})).unwrap()["channel"].clone();
        session.execute("playlist.addClip", &json!({"audio": channel, "track": track, "start": 0, "len": 384})).unwrap();
    }
    let mut rig = crate::rig::Rig::with(session, 1.0 / 60.0);
    let tempo = f64::from(rig.app().session.project.tempo);
    let at = |frame: f64| (frame / 8000.0 * tempo / 60.0 * f64::from(PPQ)).round() as u32;
    let open = |rig: &mut crate::rig::Rig, clip: usize| {
        let shown = rig.rect(&format!("playlist.clip.{clip}"));
        rig.click_at(pos2(shown.left() + shown.width().min(10.0) / 2.0, shown.bottom() - 5.0), json!({"button": "secondary", "alt": true}));
        rig.click("playlist.menu.chopMarkers");
    };
    open(&mut rig, 1);
    // Disabled: not even tried, so no refusal shows in the status bar.
    assert!(rig.app().session.project.clips.len() == 2 && !rig.app().status.contains("marker"), "{}", rig.app().status);
    rig.key("Escape");
    open(&mut rig, 0);
    let starts: Vec<_> = rig.app().session.project.clips.iter().filter(|c| c.track == 0).map(|c| c.start).collect();
    let expected: Vec<_> = [0.0, 2000.0, 6000.0, 12_000.0].into_iter().map(at).filter(|tick| *tick < 384).collect();
    assert_eq!(starts, expected);
}

#[test]
fn playlist_curves_sample_only_requested_placements_and_follow_their_trim() {
    use loopcraft_project::{AutoPoint, AutomationClip};

    let session = loopcraft_engine::Session::default();
    let placement =
        |start| Clip { track: 0, start, len: 96, offset: 12, source: ClipSource::Automation { index: 0 }, muted: false, group: 0, audio: Default::default() };
    let curve = AutomationClip { points: vec![AutoPoint::at(0, 0.2), AutoPoint::at(120, 0.8)], ..AutomationClip::default() };
    let project = Project { clips: vec![placement(960), placement(24)], automation: vec![curve], ..Project::default() };
    let lane = lane_data(&session, &project, session.revision, 0, &[0, 1]);
    let sampled = || lane.lines.iter().filter(|curve| curve.line.get().is_some()).count();
    assert!(lane.hint_of(ClipId(0)).is_some());
    assert_eq!(sampled(), 0);
    let shown = lane.line_of(ClipId(1)).unwrap();
    assert_eq!(shown.points[0].0, grid::tick(12.0));
    assert_eq!(shown.key, "playlist.clip1.curve");
    assert!(shown.heard.is_none());
    assert!(std::ptr::eq(shown.trace.unwrap(), lane.line_of(ClipId(1)).unwrap().trace.unwrap()));
    assert_eq!(sampled(), 1);
    assert_eq!(lane.line_of(ClipId(0)).unwrap().points[0].0, grid::tick(948.0));
    assert_eq!(sampled(), 2);
}

#[test]
fn playlist_waveforms_reuse_peaks_until_the_audio_or_resolution_changes() {
    use loopcraft_engine::Session;

    let mut session = Session::default();
    session.view.browser = false;
    let mut rig = crate::rig::Rig::with(session, 1.0 / 60.0);
    let ctx = rig.h.ctx.clone();
    let session = &mut rig.h.state_mut().session;
    let audio = |amplitude| AudioBuffer { sample_rate: 8000, channels: vec![vec![amplitude; 128]] };
    let load = |s: &mut Session| {
        s.execute("channel.add", &json!({"kind":"sampler","sample":"pulse","at":0})).unwrap();
    };
    let read = |s: &Session, width| {
        let project = &s.project;
        let sample = Sample::of(s, project, project.channels[0].id).unwrap();
        sample.peaks(&ctx, project, width).unwrap()
    };
    session.add_sample("pulse", audio(0.5));
    load(session);
    let narrow = read(session, 8.0);
    assert!(Arc::ptr_eq(&narrow, &read(session, 8.0)), "another placement can share the scan");
    let wide = read(session, 32.0);
    assert!(wide.len() > narrow.len());
    assert_eq!(narrow, read(session, 8.0), "different speeds keep the right resolution");
    session.add_sample("pulse", audio(-0.5));
    let replaced = read(session, 8.0);
    assert_ne!(narrow, replaced, "same name, length and zoom, new audio");
    session.execute("file.new", &json!({})).unwrap();
    session.add_sample("pulse", audio(0.25));
    load(session);
    let opened = read(session, 8.0);
    assert_ne!(opened, replaced);
    assert_ne!(opened, narrow);
}

/// Two loop passes played from one capture (a full disk): each clip draws its own pass, from the
/// input the take was recorded from, not the start of the file's first channel.
#[test]
fn a_clip_that_plays_part_of_its_file_draws_that_part() {
    use loopcraft_engine::Session;

    let mut session = Session::default();
    session.view.browser = false;
    let mut rig = crate::rig::Rig::with(session, 1.0 / 60.0);
    let ctx = rig.h.ctx.clone();
    let s = &mut rig.h.state_mut().session;
    // Input 1 silent, input 2 quiet in the first pass and loud in the second.
    let second = [vec![0.25; 100], vec![0.75; 100]].concat();
    s.add_sample("capture", AudioBuffer { sample_rate: 8000, channels: vec![vec![0.0; 200], second] });
    for _ in 0..3 {
        s.execute("channel.add", &json!({"kind":"sampler","sample":"capture"})).unwrap();
    }
    let n = s.project.channels.len();
    for (ch, (from, to)) in Arc::make_mut(&mut s.project).channels[n - 2..].iter_mut().zip([(0.0, 0.5), (0.5, 1.0)]) {
        ch.plugin.part = Some((1, 1));
        assert!(ch.plugin.set(sampler::START, from) && ch.plugin.set(sampler::END, to));
    }
    let loudest = |i: usize| {
        let sample = Sample::of(s, &s.project, s.project.channels[i].id).unwrap();
        let peaks = sample.peaks(&ctx, &s.project, 16.0).unwrap();
        (sample.frames(), peaks.iter().fold(0.0f32, |m, p| m.max(p.1)), peaks.iter().fold(1.0f32, |m, p| m.min(p.1)))
    };
    let (whole, first, last) = (loudest(n - 3), loudest(n - 2), loudest(n - 1));
    assert_eq!(whole.1, 0.0, "a sampler that plays its file as it comes draws its first channel");
    assert!(first.0 < whole.0 && last.0 < whole.0, "a pass draws only its own frames");
    assert!(first.1 > 0.0 && first.1 < last.2, "the first pass draws its quiet input 2, all of the second its loud one");
}
