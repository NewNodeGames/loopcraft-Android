//! Save keeps what an installed plugin's own editor changed since it loaded without making that an
//! edit: no undo step, the redo kept, the project saved. Its own process: the plugin loader is set
//! once for the process.

use loopcraft_audio::hosted::{self, Loader, Note, Transport};
use loopcraft_engine::Session;
use loopcraft_project::{Hosted, Plugin, Project};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Whether the plugin gives a large state, another at each save, two in turn.
static LARGE: AtomicBool = AtomicBool::new(false);

/// How many large states the plugin gave, and the process's resident bytes when it was asked for
/// each (none where the system does not tell).
static GIVEN: AtomicUsize = AtomicUsize::new(0);
static RESIDENT_AT: [AtomicUsize; 64] = [const { AtomicUsize::new(0) }; 64];

/// The size of a large state.
const LARGE_STATE: usize = 4 << 20;

/// The process's resident bytes, where the system tells them (Linux).
fn resident() -> usize {
    let pages = std::fs::read_to_string("/proc/self/statm").ok().and_then(|statm| statm.split_whitespace().nth(1)?.parse::<usize>().ok());
    pages.unwrap_or(0) * 4096
}

/// A plugin whose state, once changed in its editor, is `tweaked`, until it stops giving one.
struct Tweaked;

/// Whether the plugin has stopped giving its state.
static SILENT: AtomicBool = AtomicBool::new(false);

/// Whether the plugin has been asked for its state.
static ASKED: AtomicBool = AtomicBool::new(false);

/// Whether the plugin's editor has changed it again, to `retweaked`.
static RETWEAKED: AtomicBool = AtomicBool::new(false);

impl hosted::Plugin for Tweaked {
    fn process(&mut self, _: &[Note], _: &Transport, _: &mut [f32], _: &mut [f32]) {}
    fn save(&mut self) -> Option<Vec<u8>> {
        ASKED.store(true, Ordering::SeqCst);
        if LARGE.load(Ordering::SeqCst) {
            let n = GIVEN.fetch_add(1, Ordering::SeqCst);
            if let Some(at) = RESIDENT_AT.get(n) {
                at.store(resident(), Ordering::SeqCst);
            }
            return Some(vec![if n % 2 == 0 { b'a' } else { b'b' }; LARGE_STATE]);
        }
        let state: &[u8] = if RETWEAKED.load(Ordering::SeqCst) { b"retweaked" } else { b"tweaked" };
        (!SILENT.load(Ordering::SeqCst)).then(|| state.to_vec())
    }
}

struct Loads;

impl Loader for Loads {
    fn load(&self, _: &Hosted, _: &[u8], _: f32, _: usize) -> Result<Box<dyn hosted::Plugin>, String> {
        Ok(Box::new(Tweaked))
    }
}

/// A session whose first channel plays the plugin, loaded, kept under the uid `uid` in the project
/// it opened (the session gives it one of its own).
fn playing(uid: u64) -> Session {
    let mut project = Project::default();
    project.channels[0].plugin = Plugin::of_hosted(Hosted { id: "synth".into(), name: "Synth".into(), uid, ..Hosted::default() }, true);
    let mut s = Session::new(project);
    s.execute("channel.select", &json!({"channel": 0})).unwrap();
    let uid = s.project.hosted().next().map_or(0, |h| h.uid);
    let loaded = (0..500).any(|_| {
        let loaded = s.with_renderer(|r| r.hosts().get(uid).is_some());
        if !loaded {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        loaded
    });
    assert!(loaded, "the plugin loads");
    s
}

#[test]
fn saving_an_installed_plugins_changed_state_is_no_edit() {
    let dir = std::env::temp_dir().join(format!("loopcraft-save-plugin-state-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    hosted::set_loader(Box::new(Loads));

    let mut s = playing(7);

    // Something to undo and something to redo, unsaved.
    for bpm in [99, 100] {
        s.execute("transport.tempo", &json!({"bpm": bpm})).unwrap();
    }
    s.execute("edit.undo", &json!({})).unwrap();
    let history = s.history();
    assert!(!history.0.is_empty() && !history.1.is_empty() && s.dirty);

    // A save that fails leaves everything as it was: the project, its file, its history.
    let blocked = dir.join("blocked.loopcraft");
    std::fs::create_dir_all(&blocked).unwrap();
    let unsaved = s.project.clone();
    let blocked = json!({"path": blocked.to_str().unwrap()});
    for (id, params) in
        [("file.save", &json!({})), ("file.saveAs", &json!({})), ("file.saveNewVersion", &json!({})), ("file.save", &blocked), ("file.saveAs", &blocked)]
    {
        ASKED.store(false, Ordering::SeqCst);
        assert!(s.execute(id, params).is_err(), "{id} {params} fails");
        assert_eq!(ASKED.load(Ordering::SeqCst), params == &blocked, "{id} {params} asks the plugin for its state only with a file to write to");
        assert!(std::sync::Arc::ptr_eq(&s.project, &unsaved), "{id} {params} leaves the project untouched");
        assert!(s.dirty && s.path.is_none(), "{id} {params} leaves it unsaved");
        assert_eq!(s.history(), history, "{id} {params} leaves the history");
    }

    for (id, name) in [("file.save", "saved"), ("file.saveAs", "saved as"), ("file.saveNewVersion", "")] {
        let params = if name.is_empty() { json!({}) } else { json!({"path": dir.join(format!("{name}.loopcraft")).to_str().unwrap()}) };
        s.execute(id, &params).unwrap();
        assert!(!s.dirty, "{id} leaves the project saved");
        assert_eq!(s.history(), history, "{id} is no edit: no undo step, the redo kept");
        let on_disk: Project = serde_json::from_slice(&std::fs::read(s.path.as_deref().unwrap()).unwrap()).unwrap();
        assert_eq!(on_disk.hosted().next().map(Hosted::state_bytes), Some(b"tweaked".to_vec()), "{id} keeps what is heard");
    }

    // What was saved stays with the open project: a save the plugin gives no state for, a copy
    // and an undo step made after the save all start from it.
    SILENT.store(true, Ordering::SeqCst);
    let states = |s: &Session| s.project.hosted().map(Hosted::state_bytes).collect::<Vec<_>>();
    s.execute("file.save", &json!({})).unwrap();
    let on_disk: Project = serde_json::from_slice(&std::fs::read(s.path.as_deref().unwrap()).unwrap()).unwrap();
    assert_eq!(on_disk.hosted().next().map(Hosted::state_bytes), Some(b"tweaked".to_vec()), "a save without a state keeps the last one");
    s.execute("channel.clone", &json!({"channel": 0})).unwrap();
    assert_eq!(states(&s), [b"tweaked".to_vec(), b"tweaked".to_vec()], "a clone made after the save copies what was saved");
    s.execute("edit.undo", &json!({})).unwrap();
    s.execute("channel.remove", &json!({"channel": 0})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!(states(&s), [b"tweaked".to_vec()], "an undo step made after the save brings back what was saved");

    // A drag that goes on after a save goes on from where it began, with what was saved.
    SILENT.store(false, Ordering::SeqCst);
    let mut s = playing(8);
    let tracks = |s: &Session| serde_json::to_value(&s.project.tracks).unwrap();
    let drag = |s: &mut Session, notches: i32| s.execute("playlist.trackHeight", &json!({"notches": notches, "drag": "height"})).unwrap();
    drag(&mut s, 2);
    let twice = tracks(&s);
    drag(&mut s, 1);
    s.execute("file.save", &json!({"path": dir.join("dragged.loopcraft").to_str().unwrap()})).unwrap();
    drag(&mut s, 2);
    assert_eq!(tracks(&s), twice, "the total counts from the start of the drag");
    assert_eq!(states(&s), [b"tweaked".to_vec()], "the drag keeps what was saved");

    // Cancelling a take saved midway still takes its notes back.
    let mut s = playing(9);
    let notes = |s: &Session| serde_json::to_value(&s.project.patterns).unwrap();
    let before = notes(&s);
    s.execute("transport.record", &json!({})).unwrap();
    for event in [json!({"from": 0}), json!({"key": 64, "start": 0})] {
        let mut event = event;
        event["drag"] = json!("take");
        s.execute("record.pass", &event).unwrap();
    }
    assert_ne!(notes(&s), before, "a note is recorded");
    s.execute("file.save", &json!({"path": dir.join("taken.loopcraft").to_str().unwrap()})).unwrap();
    assert_eq!(states(&s), [b"tweaked".to_vec()]);
    assert_eq!(s.execute("transport.cancelRecording", &json!({})).unwrap()["notes"], true);
    assert_eq!(notes(&s), before, "the take is gone");
    assert_eq!(states(&s), [b"tweaked".to_vec()], "what was saved stays");

    // A script that only saves is no edit either: no undo step, the redo kept.
    let mut s = playing(10);
    let saved = dir.join("scripted.loopcraft");
    s.execute("file.save", &json!({"path": saved.to_str().unwrap()})).unwrap();
    for bpm in [99, 100] {
        s.execute("transport.tempo", &json!({"bpm": bpm})).unwrap();
    }
    s.execute("edit.undo", &json!({})).unwrap();
    let history = s.history();
    RETWEAKED.store(true, Ordering::SeqCst);
    s.execute("script.run", &json!({"text": "file.save"})).unwrap();
    let on_disk: Project = serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    assert_eq!(on_disk.hosted().next().map(Hosted::state_bytes), Some(b"retweaked".to_vec()), "the script saves what is heard");
    assert!(!s.dirty, "the script leaves the project saved");
    assert_eq!(s.history(), history, "the script is no edit: no undo step, the redo kept");
    s.execute("edit.redo", &json!({})).unwrap();
    assert_eq!(s.project.tempo, 100.0, "the redo still replays the edit");

    // A state a script loads is an edit: its undo step takes it back with the rest.
    let mut s = playing(11);
    s.execute("file.save", &json!({"path": dir.join("loading.loopcraft").to_str().unwrap()})).unwrap();
    let mut state = s.project.channels[0].clone();
    state.plugin.hosted.as_deref_mut().unwrap().set_state(b"loaded");
    let file = dir.join("loaded.loopchan");
    std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
    let (was, tempo) = (states(&s), s.project.tempo);
    let load = json!({"channel": 0, "path": file.to_str().unwrap()});
    s.execute("script.run", &json!({"text": format!("channel.loadState {load}\ntransport.tempo {{\"bpm\": 90}}")})).unwrap();
    assert_ne!(states(&s), was, "the script loads the state");
    s.execute("edit.undo", &json!({})).unwrap();
    assert_eq!((states(&s), s.project.tempo), (was, tempo), "undo takes the loaded state back with the tempo");

    // A script saving over and over keeps no project per save: what it holds stays bounded.
    let mut s = playing(12);
    let saved = dir.join("repeated.loopcraft");
    s.execute("file.save", &json!({"path": saved.to_str().unwrap()})).unwrap();
    s.execute("transport.tempo", &json!({"bpm": 99})).unwrap();
    s.execute("edit.undo", &json!({})).unwrap();
    let history = s.history();
    LARGE.store(true, Ordering::SeqCst);
    s.execute("script.run", &json!({"text": "repeat 48 {\nfile.save\n}"})).unwrap();
    LARGE.store(false, Ordering::SeqCst);
    assert_eq!(GIVEN.load(Ordering::SeqCst), 48, "each turn asks the plugin");
    let resident_at = |n: usize| RESIDENT_AT[n].load(Ordering::SeqCst);
    let grown = resident_at(47).saturating_sub(resident_at(7));
    assert!(grown < 16 * LARGE_STATE, "40 more saves of a changed state held {grown} bytes more");
    let on_disk: Project = serde_json::from_slice(&std::fs::read(&saved).unwrap()).unwrap();
    assert_eq!(on_disk.hosted().next().map(Hosted::state_bytes), Some(vec![b'b'; LARGE_STATE]), "the last save keeps the last state");
    assert!(!s.dirty, "the script leaves the project saved");
    assert_eq!(s.history(), history, "the script is no edit: no undo step, the redo kept");
    let _ = std::fs::remove_dir_all(&dir);
}
