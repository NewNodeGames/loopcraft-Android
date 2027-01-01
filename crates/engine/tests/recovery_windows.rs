//! A window that starts while another is open does not take that window's recovery copy for work
//! a crash left behind.

use loopcraft_engine::{Session, autosave, scope};
use serde_json::json;

fn working(bpm: f64) -> Session {
    let mut s = Session::default();
    s.execute("transport.tempo", &json!({"bpm": bpm})).unwrap();
    assert!(s.autosave().unwrap());
    s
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

    // Two windows recovering the same work: the second to answer writes a copy of its own, so
    // each one's work is kept apart and a save in one removes nothing of the other's.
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
fn a_copy_whose_lock_file_cannot_be_opened_is_not_adopted_unheld() {
    scope::isolate();
    let dir = std::env::temp_dir().join(format!("loopcraft-unlockable-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    autosave::set_data_dir(dir.clone());
    drop(working(161.0));
    // The copy can be read, but its lock file cannot be opened.
    std::fs::remove_file(dir.join("autosave.lock")).unwrap();
    std::fs::create_dir(dir.join("autosave.lock")).unwrap();
    let mut s = Session::default();
    assert_eq!(s.offer_recovery().map(|(p, _)| p.tempo), Some(161.0));
    s.execute("file.recover", &json!({})).unwrap();
    // The recovered work is not kept in a copy no lock says is this window's: the autosave says why.
    assert!(s.autosave().is_err());
    // A copy nobody can hold is work left behind: another window can discard it.
    let mut other = Session::default();
    assert!(other.offer_recovery().is_some());
    other.execute("file.discardRecovery", &json!({})).unwrap();
    assert!(autosave::recovery().is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
