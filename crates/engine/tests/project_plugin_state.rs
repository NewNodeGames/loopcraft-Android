//! An installed plugin plays the settings of the project (or the state file) that was opened, and
//! Save keeps those: not the ones of the project open before it. Its own process: the plugin
//! loader is set once for the process.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use loopcraft_audio::Renderer;

use loopcraft_audio::hosted::{self, Change, Loader, Note, Transport};
use loopcraft_engine::hosting::{self, Found};
use loopcraft_engine::{Session, autosave};
use loopcraft_project::{EffectSlot, Hosted, Plugin, Project};
use serde_json::{Value, json};

/// A plugin whose whole state is the bytes it was loaded with, or the one [`turn`] gave it; and
/// the id of the plugin it is a copy of.
struct Knob(Vec<u8>, String);

/// The plugins of [`a_script_that_fails_while_a_plugin_it_brought_back_waits_to_load_keeps_its_settings`],
/// and whether they are `HOLDING`: the effect `HELD_VERB` holds back what asks it for its state
/// until the renderer `WATCHED` lets go of the instrument `UNLOADED` (by its uid), and the
/// instrument `RELOAD_SYNTH` does not load again. The tests that hold take `ONE_HOLDS` first.
static RELOAD_SYNTH: &str = "reload-synth";
static HELD_VERB: Mutex<&str> = Mutex::new("");
static ONE_HOLDS: Mutex<()> = Mutex::new(());
static HOLDING: AtomicBool = AtomicBool::new(false);
static WATCHED: Mutex<Option<Arc<Mutex<Renderer>>>> = Mutex::new(None);
static UNLOADED: AtomicU64 = AtomicU64::new(0);
/// Settings a [`Knob`] turned to fails to give.
const REFUSES: &[u8] = b"refuses";

/// Whether the renderer watched plays the instrument no longer.
fn unloaded() -> bool {
    let renderer = WATCHED.lock().unwrap().clone();
    renderer.is_none_or(|r| r.lock().unwrap().hosts().get(UNLOADED.load(Ordering::SeqCst)).is_none())
}

/// Waits until `done`, for a few seconds at most.
fn wait_for(done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

impl hosted::Plugin for Knob {
    fn process(&mut self, _: &[Note], _: &Transport, _: &mut [f32], _: &mut [f32]) {}
    fn save(&mut self) -> Option<Vec<u8>> {
        if HOLDING.load(Ordering::SeqCst) && self.1 == *HELD_VERB.lock().unwrap() {
            wait_for(unloaded);
        }
        (!self.failed()).then(|| self.0.clone())
    }
    fn failed(&self) -> bool {
        self.0 == REFUSES
    }
    fn automate(&mut self, changes: &[Change]) {
        self.0 = changes.iter().map(|change| change.id as u8).collect();
    }
}

struct Loads;

impl Loader for Loads {
    fn load(&self, hosted: &Hosted, state: &[u8], _: f32, _: usize) -> Result<Box<dyn hosted::Plugin>, String> {
        if hosted.id == RELOAD_SYNTH {
            wait_for(|| !HOLDING.load(Ordering::SeqCst));
        }
        Ok(Box::new(Knob(state.to_vec(), hosted.id.clone())))
    }
}

/// A folder of the test's own, its plugins named by it: the tests share the process's live copies.
fn folder(name: &str) -> PathBuf {
    hosted::set_loader(Box::new(Loads));
    let root = std::env::temp_dir().join(format!("loopcraft-project-plugin-state-{}", std::process::id()));
    autosave::set_data_dir(root.join("data"));
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A project with an installed instrument on its first channel and an effect on its master, both
/// kept with the settings `state`.
fn project(test: &str, state: &[u8]) -> Project {
    let plugin = |id: &str, uid| {
        let mut hosted = Hosted { id: format!("{test}-{id}"), name: id.into(), uid, ..Hosted::default() };
        hosted.set_state(state);
        hosted
    };
    let mut project = Project::default();
    project.channels[0].plugin = Plugin::of_hosted(plugin("synth", 1), true);
    project.mixer[0].effects.push(EffectSlot { plugin: Plugin::of_hosted(plugin("verb", 2), false), ..EffectSlot::default() });
    project
}

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    s.execute(id, &p).unwrap_or_else(|e| panic!("{id} {p}: {e}"))
}

/// The running copies of the project's plugins, once they are loaded.
fn running(s: &Session) -> Vec<hosted::Shared> {
    for _ in 0..1000 {
        let hosts = s.with_renderer(|r| r.hosts());
        if hosts.fits(&s.project, hosts.rate()) {
            return s.project.hosted().filter_map(|h| hosts.get(h.uid).cloned()).collect();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the plugins load");
}

/// What each of the project's plugins plays with.
fn heard(s: &Session) -> Vec<Vec<u8>> {
    running(s).iter().map(|copy| copy.lock().unwrap().save().unwrap()).collect()
}

/// Turns every plugin to `state` in its own editor.
fn turn(s: &Session, state: &[u8]) {
    let changes: Vec<Change> = state.iter().map(|b| Change { id: u32::from(*b), at: 0, value: 0.0 }).collect();
    running(s).iter().for_each(|copy| copy.lock().unwrap().automate(&changes));
}

fn on_disk(path: &str) -> Vec<Vec<u8>> {
    let project: Project = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    project.hosted().map(Hosted::state_bytes).collect()
}

fn both(state: &[u8]) -> Vec<Vec<u8>> {
    vec![state.to_vec(); 2]
}

#[test]
fn a_project_opened_after_another_plays_and_saves_its_own_plugin_settings() {
    let dir = folder("open");
    let file = |name: &str, state: &[u8]| {
        let path = dir.join(name).to_str().unwrap().to_string();
        std::fs::write(&path, serde_json::to_vec(&project("open", state)).unwrap()).unwrap();
        path
    };
    let (a, b) = (file("a.loopproj", b"a"), file("b.loopproj", b"b"));
    let mut s = Session::default();
    run(&mut s, "file.open", json!({"path": a}));
    assert_eq!(heard(&s), both(b"a"));
    turn(&s, b"turned");

    run(&mut s, "file.open", json!({"path": b}));
    // At once, while its plugins may still be loading, and once they are there.
    run(&mut s, "file.save", json!({}));
    assert_eq!(on_disk(&b), both(b"b"), "saved as soon as it is open");
    assert_eq!(heard(&s), both(b"b"));
    run(&mut s, "file.save", json!({}));
    assert_eq!(on_disk(&b), both(b"b"), "saved once its plugins play");

    // Reverted: opened again from its file, without what was turned since.
    turn(&s, b"turned");
    run(&mut s, "file.open", json!({"path": b}));
    assert_eq!(heard(&s), both(b"b"), "as the file has it");

    // By way of a project without plugins, before what it replaced is let go of.
    turn(&s, b"turned");
    run(&mut s, "file.new", json!({}));
    run(&mut s, "file.open", json!({"path": a}));
    assert_eq!(heard(&s), both(b"a"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn undo_and_redo_keep_the_running_plugins_and_what_was_turned() {
    folder("undo");
    let mut s = Session::new(project("undo", b"kept"));
    let before = running(&s);
    run(&mut s, "transport.tempo", json!({"bpm": 99}));
    turn(&s, b"turned");
    for step in ["edit.undo", "edit.redo"] {
        run(&mut s, step, json!({}));
        let now = running(&s);
        assert!(before.len() == 2 && now.iter().zip(&before).all(|(now, before)| Arc::ptr_eq(now, before)), "{step} loads nothing again");
    }
    assert_eq!(heard(&s), both(b"turned"));
}

#[test]
fn a_plugin_added_in_place_of_a_deleted_one_is_not_taken_for_it() {
    folder("again");
    let mut s = Session::new(project("again", b"kept"));
    turn(&s, b"turned");
    let deleted = s.project.mixer[0].effects[0].plugin.hosted.clone().unwrap();
    hosting::set_installed(vec![Found { id: deleted.id, name: deleted.name, ..Found::default() }]);
    run(&mut s, "mixer.removeEffect", json!({"insert": 0, "slot": 0}));
    let added = run(&mut s, "plugin.addInstalled", json!({"plugin": 0, "insert": 0}));
    assert_ne!(added["uid"], deleted.uid);
    assert_eq!(heard(&s), [b"turned".to_vec(), Vec::new()], "at its defaults");
}

#[test]
fn a_state_file_loaded_where_it_was_saved_brings_its_plugin_settings_back() {
    let dir = folder("state");
    let mut s = Session::new(project("state", b"kept"));
    running(&s);
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (channel, mixer) = (json!({"channel": 0, "path": path("synth.loopchan")}), json!({"insert": 0, "path": path("verb.loopmix")}));
    run(&mut s, "channel.saveState", channel.clone());
    run(&mut s, "mixer.saveState", mixer.clone());
    turn(&s, b"turned");
    run(&mut s, "channel.loadState", channel.clone());
    assert_eq!(heard(&s), [b"kept".to_vec(), b"turned".to_vec()], "the channel's, and the effect plays on");
    run(&mut s, "mixer.loadState", mixer);
    assert_eq!(heard(&s), both(b"kept"));

    // Onto a channel before the one it was saved from, which plays on as it was turned.
    turn(&s, b"turned");
    run(&mut s, "channel.move", json!({"channel": 0, "to": 1}));
    run(&mut s, "channel.loadState", channel);
    assert_eq!(heard(&s), [b"kept".to_vec(), b"turned".to_vec(), b"turned".to_vec()]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_state_file_from_before_with_the_uid_of_a_running_plugin_brings_its_settings_back() {
    let dir = folder("older");
    let mut s = Session::new(project("older", b"kept"));
    running(&s);
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (channel, mixer) = (path("synth.loopchan"), path("verb.loopmix"));
    run(&mut s, "channel.saveState", json!({"channel": 0, "path": channel}));
    run(&mut s, "mixer.saveState", json!({"insert": 0, "path": mixer}));
    // Files written before kept the uid the plugin had in its project.
    let mut uids = s.project.hosted().map(|h| h.uid);
    for (file, plugin) in [(&channel, "/plugin/hosted"), (&mixer, "/effects/0/plugin/hosted")] {
        let mut state: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        state.pointer_mut(plugin).unwrap()["uid"] = json!(uids.next().unwrap());
        std::fs::write(file, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    drop(uids);
    turn(&s, b"turned");
    run(&mut s, "mixer.loadState", json!({"insert": 0, "path": mixer}));
    assert_eq!(heard(&s), [b"turned".to_vec(), b"kept".to_vec()], "the effect's, and the channel plays on");
    run(&mut s, "channel.loadState", json!({"channel": 0, "path": channel}));
    assert_eq!(heard(&s), both(b"kept"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_save_that_fails_leaves_the_project_and_the_running_plugins_as_they_were() {
    let dir = folder("blocked");
    let mut s = Session::new(project("blocked", b"kept"));
    run(&mut s, "transport.tempo", json!({"bpm": 99}));
    let before = running(&s);
    turn(&s, b"turned");
    let (unsaved, history) = (s.project.clone(), s.history());
    // A folder has the file's name.
    let path = dir.join("song.loopproj");
    std::fs::create_dir_all(&path).unwrap();
    for id in ["file.save", "file.saveAs"] {
        assert!(s.execute(id, &json!({"path": path.to_str().unwrap()})).is_err(), "{id}");
        assert!(Arc::ptr_eq(&s.project, &unsaved), "{id} leaves the project untouched");
        assert!(s.dirty && s.path.is_none() && s.history() == history, "{id} leaves it unsaved, with its history");
    }
    let now = running(&s);
    assert!(now.len() == 2 && now.iter().zip(&before).all(|(now, before)| Arc::ptr_eq(now, before)), "the plugins play on");
    assert_eq!(heard(&s), both(b"turned"), "as they were turned");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn undoing_a_delete_brings_back_the_plugin_settings_as_they_were_turned() {
    folder("delete");
    let mut s = Session::new(project("delete", b"kept"));
    for (n, (id, p)) in [
        ("channel.remove", json!({"channel": 0})),
        ("mixer.removeEffect", json!({"insert": 0, "slot": 0})),
        ("script.run", json!({"text": "mixer.removeEffect {\"insert\": 0, \"slot\": 0}\nchannel.remove {\"channel\": 0}"})),
    ]
    .into_iter()
    .enumerate()
    {
        let turned = [b"turned", n.to_string().as_bytes()].concat();
        turn(&s, b"before");
        run(&mut s, "transport.tempo", json!({"bpm": 90 + n}));
        turn(&s, &turned);
        run(&mut s, id, p);
        assert!(running(&s).len() < 2, "{id} lets go of what it deleted");
        run(&mut s, "edit.undo", json!({}));
        assert_eq!(heard(&s), both(&turned), "{id} undone");

        // Redone and undone: what was turned since is what comes back.
        turn(&s, b"since");
        run(&mut s, "edit.redo", json!({}));
        running(&s);
        // Two steps at once, the second before the plugins are loaded again.
        run(&mut s, "edit.undo", json!({}));
        run(&mut s, "edit.undo", json!({}));
        assert_eq!(heard(&s), both(b"since"), "{id} undone, and the step before it");
    }
}

#[test]
fn cancelling_a_take_whose_plugin_settings_were_saved_keeps_the_edits_before_it() {
    let dir = folder("cancel");
    let path = dir.join("song.loopproj").to_str().unwrap().to_string();
    for save in ["file.save", "autosave"] {
        let mut s = Session::new(project("cancel", b"kept"));
        running(&s);
        run(&mut s, "transport.tempo", json!({"bpm": 99}));
        run(&mut s, "transport.record", json!({}));
        run(&mut s, "transport.play", json!({}));
        run(&mut s, "record.pass", json!({"from": 0, "drag": "take"}));
        run(&mut s, "record.pass", json!({"key": 64, "start": 0, "drag": "take"}));
        // During the take: the settings go into the project without a step of their own.
        turn(&s, b"turned");
        match save {
            "autosave" => assert!(s.autosave().unwrap()),
            _ => _ = run(&mut s, "file.save", json!({"path": path})),
        }
        assert_eq!(run(&mut s, "transport.cancelRecording", json!({}))["notes"], true, "{save}");
        assert!(s.project.patterns.iter().all(|p| p.notes.values().all(Vec::is_empty)), "{save}: the take is taken back");
        assert_eq!(s.project.tempo, 99.0, "{save}: the edit before the take stays");
        assert_eq!(heard(&s), both(b"turned"), "{save}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn undoing_deletes_merged_into_one_step_brings_back_every_plugin_as_it_was_turned() {
    folder("merged");
    let mut project = project("merged", b"kept");
    let mut second = project.mixer[0].effects[0].clone();
    second.plugin.hosted.as_mut().unwrap().uid = 3;
    project.mixer[0].effects.push(second);
    let mut s = Session::new(project);
    turn(&s, b"turned");
    for _ in 0..2 {
        run(&mut s, "mixer.removeEffect", json!({"insert": 0, "slot": 0, "drag": "remove"}));
    }
    assert_eq!(running(&s).len(), 1);
    run(&mut s, "edit.undo", json!({}));
    assert_eq!(heard(&s), vec![b"turned".to_vec(); 3]);
}

#[test]
fn a_script_that_fails_after_a_delete_leaves_the_plugin_settings_as_they_were_turned() {
    folder("fail");
    let mut s = Session::new(project("fail", b"kept"));
    turn(&s, b"turned");
    let text = "channel.remove {\"channel\": 0}\nmixer.removeEffect {\"insert\": 0, \"slot\": 0}\nmixer.removeEffect {\"insert\": 0, \"slot\": 0}";
    assert!(s.execute("script.run", &json!({"text": text})).is_err());
    // What they are loaded with, should the script have let go of them already.
    assert_eq!(s.project.hosted().map(Hosted::state_bytes).collect::<Vec<_>>(), both(b"turned"));
    assert_eq!(heard(&s), both(b"turned"));
}

#[test]
fn a_script_that_fails_while_a_plugin_it_brought_back_waits_to_load_keeps_its_settings() {
    folder("reload");
    let _one = ONE_HOLDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut s = Session::new(project("reload", b"kept"));
    running(&s);
    turn(&s, b"turned");
    // The script deletes the instrument, and goes on once its copy is let go of (the effect's copy
    // asks for that). The instrument the undo brings back is still waiting to load again when the
    // script fails.
    let instrument = s.project.channels[0].plugin.hosted.as_deref().map_or(0, |h| h.uid);
    *HELD_VERB.lock().unwrap() = "reload-verb";
    UNLOADED.store(instrument, Ordering::SeqCst);
    *WATCHED.lock().unwrap() = Some(s.renderer.clone());
    HOLDING.store(true, Ordering::SeqCst);
    let text = "channel.remove {\"channel\": 0}\nmixer.copyEffect {\"insert\": 0, \"slot\": 0}\nedit.undo\nchannel.select {\"channel\": 99}";
    let failed = s.execute("script.run", &json!({"text": text}));
    let not_loaded = s.with_renderer(|r| r.hosts().get(instrument).is_none());
    HOLDING.store(false, Ordering::SeqCst);
    *WATCHED.lock().unwrap() = None;
    assert!(failed.is_err());
    assert!(not_loaded, "the instrument is not loaded again yet when the script fails");
    assert_eq!(s.project.channels[0].plugin.hosted.as_deref().map(Hosted::state_bytes), Some(b"turned".to_vec()), "what it loads again with");
    assert_eq!(heard(&s), both(b"turned"));
}

#[test]
fn a_script_that_fails_after_it_carried_on_a_gesture_that_let_go_of_a_plugin_keeps_its_settings() {
    let dir = folder("preset");
    let _one = ONE_HOLDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut s = Session::new(project("preset", b"kept"));
    running(&s);
    let path = dir.join("synth.loopchan").to_str().unwrap().to_string();
    run(&mut s, "channel.saveState", json!({"channel": 0, "path": path}));
    // A state loaded under a drag key: the instrument it puts in is not in the start of the step.
    let load = json!({"channel": 0, "path": path, "drag": "preset"});
    run(&mut s, "channel.loadState", load.clone());
    let loaded = s.project.channels[0].plugin.hosted.as_deref().map_or(0, |h| h.uid);
    turn(&s, b"turned");
    // The script loads the state again in the same gesture, and goes on once the instrument it
    // replaced is let go of (the effect's copy asks for that) before it fails.
    *HELD_VERB.lock().unwrap() = "preset-verb";
    UNLOADED.store(loaded, Ordering::SeqCst);
    *WATCHED.lock().unwrap() = Some(s.renderer.clone());
    HOLDING.store(true, Ordering::SeqCst);
    let text = format!("channel.loadState {load}\nmixer.copyEffect {{\"insert\": 0, \"slot\": 0}}\nchannel.select {{\"channel\": 99}}");
    let failed = s.execute("script.run", &json!({"text": text}));
    HOLDING.store(false, Ordering::SeqCst);
    *WATCHED.lock().unwrap() = None;
    assert!(failed.is_err());
    assert_eq!(s.project.channels[0].plugin.hosted.as_deref().map(Hosted::state_bytes), Some(b"turned".to_vec()), "what it loads again with");
    assert_eq!(heard(&s), both(b"turned"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_script_that_fails_after_a_step_or_a_new_project_let_go_of_a_plugin_keeps_its_settings() {
    folder("stepped");
    let uid = |plugin: &Plugin| plugin.hosted.as_deref().map_or(0, |h| h.uid);
    let clone = |p: &Project| vec![uid(&p.channels[1].plugin)];
    let effect = |p: &Project| vec![uid(&p.mixer[0].effects[0].plugin)];
    let all = |p: &Project| p.hosted().map(|h| h.uid).collect();
    let cases: [(&str, &str, &dyn Fn(&Project) -> Vec<u64>); 3] = [
        ("channel.clone {\"channel\": 0}", "edit.undo", &clone),
        ("mixer.removeEffect {\"insert\": 0, \"slot\": 0}\nedit.undo", "edit.redo", &effect),
        ("", "file.new", &all),
    ];
    for (n, (before, script, gone)) in cases.into_iter().enumerate() {
        let mut s = Session::new(project(&format!("stepped-{n}"), b"kept"));
        for line in before.lines() {
            let (id, p) = line.split_once(' ').unwrap_or((line, "{}"));
            run(&mut s, id, serde_json::from_str(p).unwrap());
        }
        turn(&s, b"turned");
        let gone = gone(&s.project);
        let text = format!("{script}\nchannel.select {{\"channel\": 99}}");
        assert!(s.execute("script.run", &json!({"text": text})).is_err(), "{script}");
        let states: Vec<_> = s.project.hosted().filter(|h| gone.contains(&h.uid)).map(Hosted::state_bytes).collect();
        assert_eq!(states, vec![b"turned".to_vec(); gone.len()], "{script}: what the plugins it let go of load again with");
        assert!(heard(&s).iter().all(|state| state == b"turned"), "{script}");
    }
}

#[test]
fn a_script_that_fails_without_removing_a_plugin_leaves_the_project_as_it_was() {
    folder("refused");
    let mut s = Session::new(project("refused", b"kept"));
    let before = running(&s);
    turn(&s, b"turned");
    let unsaved = s.project.clone();
    assert!(s.execute("script.run", &json!({"text": "channel.select {\"channel\": 99}"})).is_err());
    assert!(Arc::ptr_eq(&s.project, &unsaved), "the project holds the settings it had");
    let now = running(&s);
    assert!(now.len() == 2 && now.iter().zip(&before).all(|(now, before)| Arc::ptr_eq(now, before)), "the plugins play on");
    assert_eq!(heard(&s), both(b"turned"));
}

#[test]
fn a_gesture_command_that_fails_after_the_settings_are_stored_keeps_them() {
    let dir = folder("drag");
    let path = dir.join("song.loopproj").to_str().unwrap().to_string();
    for save in ["file.save", "autosave"] {
        let mut s = Session::new(project("drag", b"kept"));
        running(&s);
        run(&mut s, "playlist.trackHeight", json!({"notches": 1, "drag": "height"}));
        turn(&s, save.as_bytes());
        // The save takes the settings into the project, in the middle of the drag.
        match save {
            "autosave" => assert!(s.autosave().unwrap()),
            _ => _ = run(&mut s, "file.save", json!({"path": path})),
        }
        let stored = s.project.clone();
        assert_eq!(stored.hosted().map(Hosted::state_bytes).collect::<Vec<_>>(), both(save.as_bytes()), "{save}");
        assert!(s.execute("playlist.trackHeight", &json!({"notches": "many", "drag": "height"})).is_err());
        assert!(Arc::ptr_eq(&s.project, &stored), "{save}: the project holds the settings stored, not the drag's first ones");
        assert_eq!(heard(&s), both(save.as_bytes()), "{save}");
        // The drag goes on from where it began, in the one step.
        run(&mut s, "playlist.trackHeight", json!({"notches": 2, "drag": "height"}));
        assert_eq!(s.history().0, ["Track height"], "{save}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn redoing_an_added_plugin_brings_back_the_settings_it_was_given() {
    folder("redo");
    let mut s = Session::new(project("redo", b"kept"));
    run(&mut s, "channel.clone", json!({"channel": 0}));
    turn(&s, b"turned");
    run(&mut s, "edit.undo", json!({}));
    assert_eq!(running(&s).len(), 2);
    run(&mut s, "edit.redo", json!({}));
    assert_eq!(heard(&s), vec![b"turned".to_vec(); 3]);
}

#[test]
fn a_copy_has_the_settings_the_plugin_has_now_and_leaves_that_one_running() {
    let dir = folder("copy");
    let mut s = Session::new(project("copy", b"kept"));
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (channel, mixer) = (path("synth.loopchan"), path("verb.loopmix"));
    turn(&s, b"turned");
    run(&mut s, "channel.saveState", json!({"channel": 0, "path": channel}));
    run(&mut s, "mixer.saveState", json!({"insert": 0, "path": mixer}));
    run(&mut s, "channel.clone", json!({"channel": 0}));
    run(&mut s, "mixer.duplicate", json!({"insert": 0, "to": 2}));
    assert_eq!(heard(&s), vec![b"turned".to_vec(); 4]);

    // Pasted onto a track before the one it is copied from, which was turned again since.
    let before = running(&s);
    turn(&s, b"since");
    run(&mut s, "mixer.copyEffect", json!({"insert": 2, "slot": 0}));
    turn(&s, b"later");
    run(&mut s, "mixer.pasteEffect", json!({"insert": 1}));
    let mut now = running(&s);
    assert_eq!(now.remove(3).lock().unwrap().save().unwrap(), b"since", "as it was copied");
    assert!(now.iter().zip(&before).all(|(now, before)| Arc::ptr_eq(now, before)), "the others play on");

    // In another session, while the copies of this one play on turned since.
    let mut other = Session::default();
    run(&mut other, "channel.loadState", json!({"channel": 0, "path": channel}));
    run(&mut other, "mixer.loadState", json!({"insert": 0, "path": mixer}));
    assert_eq!(heard(&other), both(b"turned"), "the files have them");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_copy_or_a_state_file_of_a_plugin_that_fails_to_give_its_settings_says_so() {
    let dir = folder("refused");
    let mut s = Session::new(project("refused", b"saved"));
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    turn(&s, REFUSES);
    let warned = |answer: Value| answer["warnings"].as_array().map_or(0, Vec::len);
    assert_eq!(warned(run(&mut s, "channel.saveState", json!({"channel": 0, "path": path("synth.loopchan")}))), 1);
    assert_eq!(warned(run(&mut s, "mixer.saveState", json!({"insert": 0, "path": path("verb.loopmix")}))), 1);
    assert_eq!(warned(run(&mut s, "channel.clone", json!({"channel": 0}))), 1);
    assert_eq!(warned(run(&mut s, "mixer.duplicate", json!({"insert": 0, "to": 2}))), 1);
    assert_eq!(warned(run(&mut s, "mixer.copyEffect", json!({"insert": 0, "slot": 0}))), 1);
    // Cloned with another channel, whose copy gives its settings.
    let answer = run(&mut s, "channel.clone", json!({"channels": [0, 2]}));
    assert!(says(&answer, "synth"), "{answer}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Whether `answer` warns of the plugin `name`.
fn says(answer: &Value, name: &str) -> bool {
    answer["warnings"].as_array().is_some_and(|said| said.len() == 1 && said.iter().filter_map(Value::as_str).all(|w| w.starts_with(name)))
}

#[test]
fn letting_go_of_a_plugin_that_fails_to_give_its_settings_says_so_and_undo_brings_back_those_kept() {
    folder("refused-delete");
    let mut s = Session::new(project("refused-delete", b"saved"));
    turn(&s, REFUSES);
    let answer = run(&mut s, "channel.remove", json!({"channel": 0}));
    assert!(says(&answer, "synth"), "{answer}");
    assert_eq!(running(&s).len(), 1, "the renderer lets go of it");
    let answer = run(&mut s, "edit.undo", json!({}));
    assert!(answer.get("warnings").is_none(), "{answer}");
    let uid = s.project.channels[0].plugin.hosted.as_ref().unwrap().uid;
    running(&s);
    let synth = s.with_renderer(|r| r.hosts()).get(uid).cloned().unwrap();
    assert_eq!(synth.lock().unwrap().save(), Some(b"saved".to_vec()), "it comes back with those the project held");
}

#[test]
fn a_session_made_from_a_project_with_the_uids_of_another_sessions_plugins_plays_and_saves_its_own() {
    let dir = folder("sessions");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    std::fs::write(path("a.loopproj"), serde_json::to_vec(&project("sessions", b"a")).unwrap()).unwrap();
    let mut first = Session::default();
    run(&mut first, "file.open", json!({"path": path("a.loopproj")}));
    turn(&first, b"turned");

    // The same plugins under the same uids, with settings of their own.
    let mut same = (*first.project).clone();
    assert!(same.hosted_mut().all(|hosted| hosted.set_state(b"b")));
    let mut second = Session::new(same);
    assert_eq!(heard(&second), both(b"b"));
    run(&mut second, "file.saveAs", json!({"path": path("b.loopproj")}));
    assert_eq!(on_disk(&path("b.loopproj")), both(b"b"));
    assert_eq!(heard(&first), both(b"turned"), "the first plays on as it was turned");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn sessions_made_at_the_same_time_give_their_plugins_uids_of_their_own() {
    folder("together");
    let made: Vec<_> =
        (0..8).map(|_| std::thread::spawn(|| Session::new(project("together", b"kept")).project.hosted().map(|h| h.uid).collect::<Vec<_>>())).collect();
    let uids: Vec<u64> = made.into_iter().flat_map(|made| made.join().unwrap()).collect();
    let apart: std::collections::BTreeSet<_> = uids.iter().collect();
    assert_eq!(apart.len(), uids.len(), "no uid twice: {uids:?}");
}

#[test]
fn a_project_with_the_highest_uid_leaves_uids_for_the_next_ones() {
    let dir = folder("highest");
    let path = dir.join("next.loopproj").to_str().unwrap().to_string();
    std::fs::write(&path, serde_json::to_vec(&project("highest", b"next")).unwrap()).unwrap();
    let mut first = project("highest", b"first");
    first.hosted_mut().for_each(|hosted| hosted.uid = u64::MAX);
    let mut s = Session::new(first);
    assert_eq!(heard(&s), both(b"first"));
    run(&mut s, "file.open", json!({"path": path}));
    assert!(s.project.uids_given(), "each has one of its own");
    assert_eq!(heard(&s), both(b"next"));
    std::fs::remove_dir_all(&dir).unwrap();
}
