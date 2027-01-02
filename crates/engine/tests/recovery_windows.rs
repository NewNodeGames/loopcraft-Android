//! A window that starts while another is open does not take that window's recovery copy for work
//! a crash left behind.

use std::path::{Path, PathBuf};

use loopcraft_engine::{Session, autosave, scope};
use serde_json::json;

fn working(bpm: f64) -> Session {
    let mut s = Session::default();
    s.execute("transport.tempo", &json!({"bpm": bpm})).unwrap();
    assert!(s.autosave().unwrap());
    s
}

/// The recovery copies in `dir`.
fn copies(dir: &PathBuf) -> Vec<PathBuf> {
    let files = std::fs::read_dir(dir).unwrap().flatten().map(|file| file.path());
    files.filter(|path| path.extension().is_some_and(|ext| ext == "loopproj")).collect()
}

/// Puts a folder where `copy`'s lock file is, so that no session can open it. The file is moved
/// aside rather than removed: on Windows a file a session still has open keeps its name until it is
/// closed, but a moved one gives its name up at once.
fn make_lock_unopenable(copy: &Path) {
    let lock = copy.with_extension("lock");
    std::fs::rename(&lock, copy.with_extension("moved")).unwrap();
    std::fs::create_dir(&lock).unwrap();
}

#[test]
fn a_running_windows_copy_is_neither_offered_nor_discarded_nor_shared() {
    scope::isolate();
    // The first window has unsaved work, kept in its copy; a second one starts.
    let mut first = working(141.0);
    let mut second = Session::default();
    assert!(second.offer_recovery().is_none(), "nothing was left behind");
    second.execute("file.discardRecovery", &json!({})).unwrap();
    assert!(second.execute("file.recover", &json!({})).is_err(), "nothing to recover");
    assert_eq!(autosave::recovery().map(|p| p.tempo), Some(141.0), "the first window's copy stays");

    // The first window crashes: the next start offers its work.
    drop(first);
    let mut third = Session::default();
    assert_eq!(third.offer_recovery().map(|(p, _)| p.tempo), Some(141.0));
    third.execute("file.recover", &json!({})).unwrap();
    // The recovered work's copy is now the third window's: a fourth does not offer it.
    let mut fourth = Session::default();
    assert!(fourth.offer_recovery().is_none());

    // Two windows recovering the same work each keep a copy of their own, and a save in one
    // removes nothing of the other's.
    first = working(151.0);
    drop(first);
    let (mut a, mut b) = (Session::default(), Session::default());
    assert_eq!(a.offer_recovery().map(|(p, _)| p.tempo), Some(151.0));
    assert_eq!(b.offer_recovery().map(|(p, _)| p.tempo), Some(151.0));
    a.execute("file.recover", &json!({})).unwrap();
    b.execute("file.recover", &json!({})).unwrap();
    b.execute("transport.tempo", &json!({"bpm": 152})).unwrap();
    assert!(b.autosave().unwrap());
    b.clear_autosave();
    drop(a);
    let mut next = Session::default();
    assert_eq!(next.offer_recovery().map(|(p, _)| p.tempo), Some(151.0), "the first to recover keeps its copy");
    next.execute("file.discardRecovery", &json!({})).unwrap();
    third.clear_autosave();
    assert!(autosave::recovery().is_none());
}

#[test]
fn a_copy_whose_lock_cannot_be_looked_at_is_neither_offered_nor_discarded() {
    scope::isolate();
    let dir = std::env::temp_dir().join(format!("loopcraft-unlockable-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    autosave::set_data_dir(dir.clone());
    // A window holds its copy, but another cannot open the lock file: a folder is in its place.
    let first = working(161.0);
    let (copy, others) = copies(&dir).split_first().map(|(copy, others)| (copy.clone(), others.len())).unwrap();
    assert_eq!(others, 0);
    let lock = copy.with_extension("lock");
    make_lock_unopenable(&copy);
    let mut s = Session::default();
    assert!(s.offer_recovery().is_none(), "whose copy it is can't be told");
    s.execute("file.discardRecovery", &json!({})).unwrap();
    assert!(s.execute("file.recover", &json!({})).is_err());
    drop(first);
    assert!(copy.exists(), "the copy stays");

    // Once the lock can be looked at, the copy of the window that is gone is offered.
    std::fs::remove_dir(&lock).unwrap();
    let mut next = Session::default();
    assert_eq!(next.offer_recovery().map(|(p, _)| p.tempo), Some(161.0));
    next.execute("file.discardRecovery", &json!({})).unwrap();
    assert!(copies(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Windows answer late about a copy that another window recovered and holds, as it could write no
/// copy of its own: none removes it or takes it for its own.
#[test]
fn a_late_answer_leaves_a_copy_another_window_holds() {
    scope::isolate();
    let dir = std::env::temp_dir().join(format!("loopcraft-held-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    autosave::set_data_dir(dir.clone());
    drop(working(181.0));
    let source = copies(&dir).pop().unwrap();
    let mut windows: Vec<Session> = (0..4).map(|_| Session::default()).collect();
    for window in &mut windows {
        assert_eq!(window.offer_recovery().map(|(p, _)| p.tempo), Some(181.0));
    }
    let [first, second, discards, recovers] = &mut windows[..] else { unreachable!() };

    // Nothing can be written where copies go: both that recover keep working without a new copy.
    let blocked = dir.join("blocked");
    std::fs::write(&blocked, b"").unwrap();
    autosave::set_data_dir(blocked.clone());
    for window in [&mut *first, &mut *second] {
        let warnings = window.execute("file.recover", &json!({})).unwrap()["warnings"].to_string();
        assert!(warnings.contains("no new recovery copy"), "{warnings}");
    }
    autosave::set_data_dir(dir.clone());
    // The second has a copy of its own once it can, and goes on without touching the first's.
    assert!(second.autosave().unwrap());
    assert!(source.exists() && copies(&dir).len() == 2, "the first window's copy stays");
    second.clear_autosave();
    assert!(source.exists());
    // A late Discard, and a late Recover that writes a copy of its own, leave it too.
    discards.execute("file.discardRecovery", &json!({})).unwrap();
    recovers.execute("file.recover", &json!({})).unwrap();
    assert!(source.exists() && copies(&dir).len() == 2);
    recovers.clear_autosave();
    assert_eq!(copies(&dir), std::slice::from_ref(&source));
    windows.clear();

    // A copy whose lock can't be looked at since it was offered stays as well.
    drop(working(182.0));
    let mut late = Session::default();
    assert_eq!(late.offer_recovery().map(|(p, _)| p.tempo), Some(182.0));
    let left = copies(&dir).into_iter().find(|path| *path != source).unwrap();
    // The lock file stays with the copy of a window that ended; a folder takes its place.
    make_lock_unopenable(&left);
    late.execute("file.discardRecovery", &json!({})).unwrap();
    assert!(left.exists());
    std::fs::remove_dir(left.with_extension("lock")).unwrap();
    for _ in 0..2 {
        Session::default().execute("file.discardRecovery", &json!({})).unwrap();
    }
    assert!(copies(&dir).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// One window answers late, after another recovered the same work, changed it, kept it in its own
/// copy, and crashed.
#[test]
fn a_late_answer_is_about_the_work_it_showed() {
    for command in ["file.recover", "file.discardRecovery"] {
        scope::isolate();
        drop(working(171.0));
        let mut late = Session::default();
        assert_eq!(late.offer_recovery().map(|(p, _)| p.tempo), Some(171.0));
        let mut first = Session::default();
        first.offer_recovery().unwrap();
        first.execute("file.recover", &json!({})).unwrap();
        first.execute("transport.tempo", &json!({"bpm": 172})).unwrap();
        assert!(first.autosave().unwrap());
        drop(first);

        late.execute(command, &json!({})).unwrap();
        if command == "file.recover" {
            assert_eq!(late.project.tempo, 171.0, "what was shown is recovered");
        }
        let mut next = Session::default();
        assert_eq!(next.offer_recovery().map(|(p, _)| p.tempo), Some(172.0), "{command}: the newer work stays");
        next.execute("file.discardRecovery", &json!({})).unwrap();
        late.clear_autosave();
        assert!(autosave::recovery().is_none(), "{command}");
    }
}
