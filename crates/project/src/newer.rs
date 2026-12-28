//! Reading a project file. A file from a later LoopCraft may hold what this one does not know: an
//! instrument, an effect, a playlist clip, an automation target or a marker of a kind added since.
//! Each such part is left out and the rest loads, as [`Project::sanitise`] says ("what this one does
//! not know was left out"); what named a part left out is cleared by the same pass. A file of this
//! version or an older one is held to the format as it stands: one it does not fit is damaged.

use std::collections::HashMap;

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{AutomationClip, Channel, Clip, ClipSource, ControllerLink, EffectSlot, Marker, Plugin, PluginKind, Project, SurfaceControl, Target, VERSION};

impl Project {
    /// Reads a project file: open, a backup, a package, a template. Fails for what is no project, and for
    /// a file of this version or an older one that does not fit the format.
    pub fn from_json(bytes: &[u8]) -> serde_json::Result<Project> {
        let strict = match serde_json::from_slice::<Project>(bytes) {
            Ok(project) => return Ok(project),
            Err(e) => e,
        };
        let Ok(mut doc) = serde_json::from_slice::<Value>(bytes) else { return Err(strict) };
        let Some(version) = doc.get("version").and_then(Value::as_u64).filter(|version| *version >= u64::from(VERSION)) else {
            return Err(strict);
        };
        let mut left = LeftOut::take(&mut doc);
        // A later build can add an instrument, an effect or another kind without a new format
        // number: in a file of this format only a name this version does not know is left out.
        if version == u64::from(VERSION) && left.damaged {
            return Err(strict);
        }
        let Ok(mut project) = serde_json::from_value::<Project>(doc) else { return Err(strict) };
        left.follow(&mut project);
        project.read_in_part = Some(std::mem::take(&mut left.notes));
        Ok(project)
    }
}

/// What [`LeftOut::take`] left out, by where it was.
struct LeftOut {
    /// The channels left out, in order.
    channels: Vec<usize>,
    /// The channels with a Sampler in the place of an instrument this version does not know, in order.
    stood_in: Vec<usize>,
    /// The effect slots left out, as (mixer track, slot), in order.
    slots: Vec<(usize, usize)>,
    /// The automation clips left out, in order.
    automation: Vec<usize>,
    /// Whether an element did not fit for another reason than a name this version does not know.
    damaged: bool,
    /// What the user is told beyond "what this one does not know was left out".
    notes: Vec<String>,
}

fn fits<T: DeserializeOwned>(value: &Value) -> bool {
    T::deserialize(value).is_ok()
}

/// Whether `value` is a `T` but for a name (an instrument, an effect, a target…) this version does not know.
fn unknown<T: DeserializeOwned>(value: &Value) -> bool {
    T::deserialize(value).is_err_and(|e| e.to_string().starts_with("unknown variant"))
}

/// Leaves out of the list at `key` each element that is no `T` once `repair` has had its go at it; returns the places of those left out.
fn keep<T: DeserializeOwned>(doc: &mut Value, key: &str, repair: impl Fn(&mut Value), damaged: &mut bool) -> Vec<usize> {
    let Some(Value::Array(items)) = doc.get_mut(key) else { return Vec::new() };
    let (mut gone, mut at) = (Vec::new(), 0);
    items.retain_mut(|item| {
        *damaged |= !fits::<T>(item) && !unknown::<T>(item);
        repair(item);
        let fits = fits::<T>(item);
        if !fits {
            gone.push(at);
        }
        at += 1;
        fits
    });
    gone
}

/// A link to something this version does not know is a link to nothing.
fn unlink(item: &mut Value) {
    for key in ["link", "target"] {
        if let Some(target) = item.get_mut(key).filter(|target| !fits::<Target>(target)) {
            *target = Value::Null;
        }
    }
}

/// [`unlink`] for an effect slot. One that holds an instrument is left out here, where the slots
/// after it are renumbered, not by [`Project::sanitise`], which would leave their numbers as they were.
fn effect(item: &mut Value) {
    unlink(item);
    if EffectSlot::deserialize(&*item).is_ok_and(|slot| slot.plugin.kind.is_generator()) {
        *item = Value::Null;
    }
}

fn as_is(_: &mut Value) {}

/// A channel whose instrument this version does not know keeps its place, its notes, its clips and
/// what drives it: muted, with a Sampler in the instrument's place. Returns what to tell the user.
fn stand_in(channel: &mut Value) -> Option<String> {
    if fits::<Channel>(channel) || channel.get("plugin").is_none_or(|plugin| !unknown::<Plugin>(plugin)) {
        return None;
    }
    let mut kept = channel.clone();
    kept["plugin"] = serde_json::to_value(Plugin::new(PluginKind::Sampler)).ok()?;
    kept["muted"] = Value::Bool(true);
    let name = Channel::deserialize(&kept).ok()?.name;
    *channel = kept;
    Some(format!("the channel '{name}' plays an instrument this LoopCraft does not know: it is muted, with its notes, and a Sampler in its place"))
}

impl LeftOut {
    fn take(doc: &mut Value) -> Self {
        let mut damaged = false;
        let (mut notes, mut stood_in) = (Vec::new(), Vec::new());
        if let Some(Value::Array(channels)) = doc.get_mut("channels") {
            for (row, channel) in channels.iter_mut().enumerate() {
                notes.extend(stand_in(channel).inspect(|_| stood_in.push(row)));
            }
        }
        let channels = keep::<Channel>(doc, "channels", as_is, &mut damaged);
        let mut slots = Vec::new();
        if let Some(Value::Array(mixer)) = doc.get_mut("mixer") {
            for (insert, track) in mixer.iter_mut().enumerate() {
                slots.extend(keep::<EffectSlot>(track, "effects", effect, &mut damaged).into_iter().map(|slot| (insert, slot)));
            }
        }
        let automation = keep::<AutomationClip>(doc, "automation", as_is, &mut damaged);
        keep::<ControllerLink>(doc, "controllers", as_is, &mut damaged);
        keep::<SurfaceControl>(doc, "surface", unlink, &mut damaged);
        keep::<Clip>(doc, "clips", as_is, &mut damaged);
        keep::<Marker>(doc, "markers", as_is, &mut damaged);
        if let Some(Value::Array(arrangements)) = doc.get_mut("arrangements") {
            for arrangement in arrangements {
                keep::<Clip>(arrangement, "clips", as_is, &mut damaged);
                keep::<Marker>(arrangement, "markers", as_is, &mut damaged);
            }
        }
        LeftOut { channels, stood_in, slots, automation, damaged, notes }
    }

    /// Renumbers what names an effect slot or an automation clip by its place, so it names the same
    /// one; what named one left out names none, which [`Project::sanitise`] then clears.
    fn follow(&self, project: &mut Project) {
        let slots = &self.slots;
        let reslot = |target: &mut Target| {
            let (Target::EffectMix { insert, slot }
            | Target::EffectEnabled { insert, slot }
            | Target::EffectParam { insert, slot, .. }
            | Target::EffectPluginParam { insert, slot, .. }) = target
            else {
                return;
            };
            let first = slots.partition_point(|gone| gone.0 < *insert);
            *slot = match slots.binary_search(&(*insert, *slot)) {
                Ok(_) => usize::MAX,
                Err(at) => *slot - (at - first),
            };
        };
        project.automation.iter_mut().map(|clip| &mut clip.target).for_each(reslot);
        project.controllers.iter_mut().map(|link| &mut link.target).for_each(reslot);
        project.mixer.iter_mut().flat_map(|insert| &mut insert.effects).filter_map(|slot| slot.link.as_mut()).for_each(reslot);
        project.surface.iter_mut().filter_map(|control| control.target.as_mut()).for_each(reslot);
        let gone = &self.automation;
        for clip in project.clip_lists().flatten() {
            if let ClipSource::Automation { index } = &mut clip.source {
                *index = match gone.binary_search(index) {
                    Ok(_) => usize::MAX,
                    Err(before) => *index - before,
                };
            }
        }
        // A parameter of an instrument this version does not know is none of the Sampler in its
        // place: what drove one drives nothing, which `sanitise` then clears. The channel's own
        // volume, pan, pitch and settings stay driven. A target goes to the first channel of its id.
        let mut stood = vec![false; project.channels.len()];
        for row in self.stood_in.iter().map(|row| row - self.channels.partition_point(|gone| gone < row)) {
            if let Some(stood) = stood.get_mut(row) {
                *stood = true;
            }
        }
        let mut first: HashMap<u32, bool> = HashMap::with_capacity(stood.len());
        for (channel, stood) in project.channels.iter().zip(stood) {
            first.entry(channel.id).or_insert(stood);
        }
        let unplug = |target: &mut Target| {
            if let Target::ChannelParam { channel, param } = target
                && first.get(channel) == Some(&true)
            {
                *param = usize::MAX;
            }
        };
        let mut targets: Vec<&mut Target> = project.automation.iter_mut().map(|clip| &mut clip.target).collect();
        targets.extend(project.controllers.iter_mut().map(|link| &mut link.target));
        targets.extend(project.mixer.iter_mut().flat_map(|insert| &mut insert.effects).filter_map(|slot| slot.link.as_mut()));
        targets.extend(project.surface.iter_mut().filter_map(|control| control.target.as_mut()));
        targets.into_iter().for_each(unplug);
        // Channels go by their rows: the ids in the file can be missing or the same.
        if !self.channels.is_empty() {
            let rows = 0..project.channels.len() + self.channels.len();
            let now: Vec<Option<usize>> = rows.map(|row| self.channels.binary_search(&row).err().map(|before| row - before)).collect();
            project.follow_rows(&now);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::{AutomationClip, Clip, ClipSource, EffectSlot, Note, Plugin, PluginKind, Project, Target, VERSION};

    fn newer(project: &Project, change: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
        let mut doc = serde_json::to_value(project).unwrap();
        doc["version"] = json!(VERSION + 1);
        change(&mut doc);
        serde_json::to_vec(&doc).unwrap()
    }

    fn clip(start: u32, source: ClipSource) -> Clip {
        serde_json::from_value(json!({"track": 0, "start": start, "len": 96, "source": source})).unwrap()
    }

    fn curve(name: &str, target: Target) -> AutomationClip {
        AutomationClip { name: name.into(), target, ..AutomationClip::default() }
    }

    /// An unknown effect, clip source and automation target are each left out on their own, and
    /// what named them by their place is renumbered or cleared, not pointed at another. The channel
    /// of an unknown instrument stays, muted, and so does what drives it.
    #[test]
    fn a_newer_file_loses_only_what_this_version_does_not_know() {
        let mut p = Project::default();
        let effect = |kind| EffectSlot { plugin: Plugin::new(kind), ..EffectSlot::default() };
        p.mixer[1].effects = vec![effect(PluginKind::Reverb), effect(PluginKind::Delay)];
        let (first, last) = (p.channels[0].id, p.channels.last().unwrap().id);
        p.automation = vec![
            curve("unknown", Target::ChannelVolume { channel: first }),
            curve("reverb", Target::EffectMix { insert: 1, slot: 0 }),
            curve("delay", Target::EffectMix { insert: 1, slot: 1 }),
            curve("synth", Target::ChannelVolume { channel: last }),
        ];
        p.clips = (0..4).map(|index| clip(index as u32 * 96, ClipSource::Automation { index })).collect();
        p.clips.push(clip(0, ClipSource::Pattern { index: 0 }));
        let unknown = newer(&p, |doc| {
            *doc["channels"].as_array_mut().unwrap().last_mut().unwrap().pointer_mut("/plugin/kind").unwrap() = json!("future-synth");
            doc["mixer"][1]["effects"][0]["plugin"]["kind"] = json!("future-reverb");
            doc["automation"][0]["target"] = json!({"type": "future-target"});
            doc["clips"][4]["source"] = json!({"type": "future-source", "index": 0});
        });
        let mut opened = Project::from_json(&unknown).unwrap_or_else(|e| panic!("refused: {e}"));
        let warnings = opened.sanitise();
        assert!(warnings.iter().any(|w| w.contains("newer LoopCraft")), "{warnings:?}");

        assert_eq!(opened.channels.len(), p.channels.len(), "the channel of the unknown instrument stays");
        let kept = opened.channels.last().unwrap();
        assert!(kept.id == last && kept.muted && !p.channels.last().unwrap().muted, "muted: {kept:?}");
        assert_eq!(opened.mixer[1].effects.len(), 1, "only the unknown effect is left out");
        assert_eq!(opened.mixer[1].effects[0].plugin.kind, PluginKind::Delay);
        // The curve of the delay names the delay at its new place; the one of the kept channel stays.
        let curves: Vec<_> = opened.automation.iter().map(|c| (c.name.as_str(), c.target.clone())).collect();
        assert_eq!(curves, [("delay", Target::EffectMix { insert: 1, slot: 0 }), ("synth", Target::ChannelVolume { channel: last })]);
        // Their playlist clips follow them; the clips of the curves left out and of the unknown source go.
        let clips: Vec<_> = opened.clips.iter().map(|c| (c.start, c.source.clone())).collect();
        assert_eq!(clips, [(2 * 96, ClipSource::Automation { index: 0 }), (3 * 96, ClipSource::Automation { index: 1 })]);
    }

    /// A later build can add an instrument or an effect without a new format number: a file of this
    /// format that names one still opens, read in part, and the notes on that channel stay.
    #[test]
    fn a_new_instrument_in_a_file_of_this_format_keeps_its_notes() {
        let mut p = Project::default();
        let id = p.channels[0].id;
        p.patterns[0].notes.insert(id, vec![Note { start: 0, len: 24, key: 60, ..Note::default() }]);
        p.mixer[1].effects = vec![EffectSlot { plugin: Plugin::new(PluginKind::Delay), ..EffectSlot::default() }];
        let mut doc = serde_json::to_value(&p).unwrap();
        doc["channels"][0]["plugin"]["kind"] = json!("future-synth");
        doc["mixer"][1]["effects"][0]["plugin"]["kind"] = json!("future-effect");
        let mut opened = Project::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap_or_else(|e| panic!("refused: {e}"));
        assert!(opened.read_in_part.is_some(), "it says it was read in part");
        let warnings = opened.sanitise();
        assert!(warnings.iter().any(|w| w.contains("newer LoopCraft")) && warnings.iter().any(|w| w.contains("muted")), "{warnings:?}");
        assert!(opened.channels[0].muted && opened.mixer[1].effects.is_empty());
        assert_eq!(opened.patterns[0].notes, p.patterns[0].notes, "the notes on the channel stay");
        assert_eq!(opened.read_in_part, None, "said once");
    }

    /// What drove a parameter of the unknown instrument drives none of the Sampler in its place;
    /// what drives the channel's volume, and the parameters of the other channels, stay.
    #[test]
    fn what_drove_an_unknown_instrument_does_not_drive_the_sampler() {
        let mut p = Project::default();
        let (id, other) = (p.channels[0].id, p.channels[1].id);
        let param = Target::ChannelParam { channel: id, param: 0 };
        p.automation = vec![
            curve("param", param.clone()),
            curve("volume", Target::ChannelVolume { channel: id }),
            curve("other", Target::ChannelParam { channel: other, param: 0 }),
        ];
        p.controllers = vec![crate::ControllerLink { channel: 0, cc: 1, target: param.clone(), mapping: crate::Mapping::default() }];
        p.surface = vec![crate::SurfaceControl { name: "Knob".into(), target: Some(param), ..Default::default() }];
        for version in [VERSION, VERSION + 1] {
            let mut doc = serde_json::to_value(&p).unwrap();
            doc["version"] = json!(version);
            doc["channels"][0]["plugin"]["kind"] = json!("future-synth");
            let mut opened = Project::from_json(&serde_json::to_vec(&doc).unwrap()).unwrap_or_else(|e| panic!("refused: {e}"));
            opened.sanitise();
            assert_eq!(opened.channels[0].plugin.kind, PluginKind::Sampler);
            let curves: Vec<_> = opened.automation.iter().map(|c| (c.name.as_str(), c.target.clone())).collect();
            let kept = [("volume", Target::ChannelVolume { channel: id }), ("other", Target::ChannelParam { channel: other, param: 0 })];
            assert_eq!(curves, kept, "version {version}");
            assert!(opened.controllers.is_empty(), "version {version}: {:?}", opened.controllers);
            assert_eq!((opened.surface.len(), &opened.surface[0].target), (1, &None), "version {version}");
        }
    }

    /// Many channels with an unknown instrument and many curves on a known one: each target is
    /// looked up once, not by scanning the rack, and the known channel stays driven.
    #[test]
    fn many_stand_ins_and_many_curves_open_in_time() {
        const MANY: usize = 40_000;
        let mut p = Project::default();
        let template = p.channels[0].clone();
        p.channels = (0..=MANY as u32).map(|id| crate::Channel { id: id + 1, ..template.clone() }).collect();
        p.automation = (0..MANY).map(|_| curve("known", Target::ChannelParam { channel: 1, param: 0 })).collect();
        p.automation.push(curve("unknown", Target::ChannelParam { channel: 2, param: 0 }));
        let unknown = newer(&p, |doc| {
            for channel in &mut doc["channels"].as_array_mut().unwrap()[1..] {
                channel["plugin"]["kind"] = json!("future-synth");
            }
        });
        let started = std::time::Instant::now();
        let opened = Project::from_json(&unknown).unwrap_or_else(|e| panic!("refused: {e}"));
        let took = started.elapsed();
        assert_eq!(opened.channels.len(), MANY + 1);
        let known = opened.automation.iter().filter(|c| c.target == Target::ChannelParam { channel: 1, param: 0 }).count();
        assert_eq!(known, MANY, "the curves of the known channel stay connected");
        assert_eq!(opened.automation.last().map(|c| c.target.clone()), Some(Target::ChannelParam { channel: 2, param: usize::MAX }));
        assert!(took < std::time::Duration::from_secs(60), "took {took:?}");
    }

    /// Places are counted within their own mixer track, past every one left out before them.
    #[test]
    fn what_named_a_slot_after_several_left_out_names_the_same_one() {
        let mut p = Project::default();
        let effect = || EffectSlot { plugin: Plugin::new(PluginKind::Reverb), ..EffectSlot::default() };
        for insert in [1, 2] {
            p.mixer[insert].effects = (0..4).map(|_| effect()).collect();
        }
        p.automation = [(1, 1), (1, 3), (2, 0), (2, 3)].map(|(insert, slot)| curve(&format!("{insert}.{slot}"), Target::EffectMix { insert, slot })).to_vec();
        let unknown = newer(&p, |doc| {
            for (insert, slot) in [(1, 0), (1, 2), (2, 1), (2, 2)] {
                doc["mixer"][insert]["effects"][slot]["plugin"]["kind"] = json!("future-effect");
            }
        });
        let opened = Project::from_json(&unknown).unwrap();
        let now: Vec<_> = opened.automation.iter().map(|c| c.target.clone()).collect();
        assert_eq!(now, [(1, 0), (1, 1), (2, 0), (2, 1)].map(|(insert, slot)| Target::EffectMix { insert, slot }));
    }

    /// An instrument in an effect slot goes too, and what named the slots after it follows them.
    #[test]
    fn an_instrument_in_an_effect_slot_moves_no_target_to_another_effect() {
        let mut p = Project::default();
        let effect = |kind| EffectSlot { plugin: Plugin::new(kind), ..EffectSlot::default() };
        p.mixer[1].effects = vec![effect(PluginKind::Sampler), effect(PluginKind::Delay), effect(PluginKind::Reverb)];
        p.automation = (0..3).map(|slot| curve(&slot.to_string(), Target::EffectMix { insert: 1, slot })).collect();
        let unknown = newer(&p, |doc| doc["channels"][0]["plugin"]["kind"] = json!("future-synth"));
        let mut opened = Project::from_json(&unknown).unwrap();
        opened.sanitise();
        assert_eq!(opened.mixer[1].effects.iter().map(|slot| slot.plugin.kind).collect::<Vec<_>>(), [PluginKind::Delay, PluginKind::Reverb]);
        let curves: Vec<_> = opened.automation.iter().map(|c| (c.name.as_str(), c.target.clone())).collect();
        assert_eq!(curves, [("1", Target::EffectMix { insert: 1, slot: 0 }), ("2", Target::EffectMix { insert: 1, slot: 1 })]);
    }

    /// An Envelope Controller stays on its channel when one before it is left out, also where the
    /// file gives it and another channel no id; one on the channel left out is on none, whatever
    /// the ids are.
    #[test]
    fn an_envelope_controller_follows_its_channel_past_one_left_out() {
        use crate::plugins::envelope_controller as ev;
        for (row, now) in [(3, 2.0), (2, 1.0), (1, 0.0)] {
            let mut p = Project::default();
            let mut plugin = Plugin::new(PluginKind::EnvelopeController);
            plugin.set(ev::CHANNEL, row as f32);
            p.mixer[1].effects = vec![EffectSlot { plugin, ..EffectSlot::default() }];
            let unknown = newer(&p, |doc| {
                // A channel of a shape this version does not know.
                doc["channels"][0]["volume"] = json!("future-volume");
                if row > 1 {
                    for channel in [1, 2] {
                        doc["channels"][channel].as_object_mut().unwrap().remove("id");
                    }
                } else {
                    doc["channels"][0].as_object_mut().unwrap().remove("id");
                    doc["channels"][1]["id"] = json!(u32::MAX);
                }
            });
            let opened = Project::from_json(&unknown).unwrap();
            assert_eq!(opened.mixer[1].effects[0].plugin.get(ev::CHANNEL), now, "row {row}");
        }
    }

    /// A link to an unknown target is cleared, and what holds it stays.
    #[test]
    fn a_link_to_an_unknown_target_is_cleared() {
        let mut p = Project::default();
        p.mixer[1].effects = vec![EffectSlot { plugin: Plugin::new(PluginKind::PeakController), ..EffectSlot::default() }];
        p.surface = vec![crate::SurfaceControl { name: "Knob".into(), target: Some(Target::Tempo), ..Default::default() }];
        let unknown = newer(&p, |doc| {
            doc["mixer"][1]["effects"][0]["link"] = json!({"type": "future-target"});
            doc["surface"][0]["target"] = json!({"type": "future-target"});
        });
        let opened = Project::from_json(&unknown).unwrap();
        assert_eq!((opened.mixer[1].effects.len(), &opened.mixer[1].effects[0].link), (1, &None));
        assert_eq!((opened.surface.len(), &opened.surface[0].target), (1, &None));
    }

    /// Only a file from a later version gets this: one of an older format that names an unknown
    /// instrument is damaged, as is one of this format with a channel of another shape, and what
    /// is no project at all, whatever its version says.
    #[test]
    fn a_damaged_file_is_still_refused() {
        let p = Project::default();
        let mut doc = serde_json::to_value(&p).unwrap();
        doc["channels"][0]["plugin"]["kind"] = json!("future-synth");
        doc["version"] = json!(VERSION - 1);
        assert!(Project::from_json(&serde_json::to_vec(&doc).unwrap()).is_err(), "an older version");
        let mut doc = serde_json::to_value(&p).unwrap();
        doc["channels"][1]["volume"] = json!("loud");
        assert!(Project::from_json(&serde_json::to_vec(&doc).unwrap()).is_err(), "this version");
        doc["channels"][0]["plugin"]["kind"] = json!("future-synth");
        assert!(Project::from_json(&serde_json::to_vec(&doc).unwrap()).is_err(), "this version, with an unknown instrument too");
        let later = VERSION + 1;
        for text in [format!(r#"{{"version": {later}, "tempo": "fast"}}"#), format!(r#"[{{"version": {later}}}]"#), format!(r#"{{"version": {later}, "#)] {
            assert!(Project::from_json(text.as_bytes()).is_err(), "{text}");
        }
    }
}
