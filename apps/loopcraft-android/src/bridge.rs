//! JNI bridge between `loopcraft-android` (`android_main` thread) and Kotlin's `MainActivity`.
//!
//! Because `android-activity 0.6.1` initializes `ndk-context` with the `Application` context,
//! `MainActivity` registers its `Activity` instance and receives SAF requests, window insets,
//! back-button callbacks, lifecycle pause/resume notifications, and audio focus events directly.
//!
//! Deadlock rule: JNI callbacks invoked from the Android main thread (`nativeSetInsets`,
//! `nativeOnBackPressed`, `nativeOnPause`, `nativeOnResume`, `nativeOnAudioFocusChanged`,
//! `nativeOnActivityResult`, `nativeOnOpenIntent`) MUST only touch lock-free atomics or short
//! leaf mutexes, never waiting on `android_main`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use android_activity::AndroidApp;
use jni::errors::LogErrorAndDefault;
use jni::objects::{JObject, JString, JValue};
use jni::refs::Global;
use jni::sys::{jboolean, jfloat, jint};
use jni::{EnvUnowned, JavaVM, jni_sig, jni_str};
use loopcraft_ui_egui::FileDialog;

use crate::insets::PhysicalInsets;
use crate::mouse::RawMouseEvent;
use crate::saf::{SafRegistry, request_for};

/// Result delivered by `MainActivity.onActivityResult`.
#[derive(Debug)]
struct SafOutcome {
    local_path: Option<String>,
    saf_uri: Option<String>,
    is_tree: bool,
}

/// Shared JVM / Activity handle bridged between Rust calls and `MainActivity`.
#[derive(Default)]
struct JvmHandle {
    jvm: Option<JavaVM>,
    activity: Option<Global<JObject<'static>>>,
}

static STATE: OnceLock<Mutex<JvmHandle>> = OnceLock::new();
static INITIALIZED: OnceLock<()> = OnceLock::new();
static INSETS_ATOM: OnceLock<Mutex<PhysicalInsets>> = OnceLock::new();
static BACK_FLAG: AtomicBool = AtomicBool::new(false);
static PAUSE_FLAG: AtomicBool = AtomicBool::new(false);
static RESUME_FLAG: AtomicBool = AtomicBool::new(false);
static FOCUS_PAUSED_FLAG: AtomicBool = AtomicBool::new(false);
static OPEN_QUEUE: OnceLock<Mutex<VecDeque<(String, String)>>> = OnceLock::new();
static MOUSE_QUEUE: OnceLock<Mutex<VecDeque<RawMouseEvent>>> = OnceLock::new();
static SAF_REGISTRY: OnceLock<Mutex<SafRegistry>> = OnceLock::new();
static REGISTRY_FILE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static PENDING_SAF: OnceLock<Mutex<Option<(i32, Sender<Option<SafOutcome>>)>>> = OnceLock::new();
static NEXT_REQ_ID: AtomicI32 = AtomicI32::new(1000);
static WAKER: OnceLock<Mutex<Option<egui::Context>>> = OnceLock::new();

const MAX_QUEUED_MOUSE_EVENTS: usize = 512;

fn insets_slot() -> &'static Mutex<PhysicalInsets> {
    INSETS_ATOM.get_or_init(|| Mutex::new(PhysicalInsets::default()))
}

fn open_queue() -> &'static Mutex<VecDeque<(String, String)>> {
    OPEN_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn mouse_queue() -> &'static Mutex<VecDeque<RawMouseEvent>> {
    MOUSE_QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Drains all queued physical mouse / wheel / hover events forwarded from `MainActivity`.
pub fn drain_mouse_events() -> Vec<RawMouseEvent> {
    mouse_queue().lock().unwrap_or_else(PoisonError::into_inner).drain(..).collect()
}

fn saf_registry() -> &'static Mutex<SafRegistry> {
    SAF_REGISTRY.get_or_init(|| Mutex::new(SafRegistry::default()))
}

fn registry_file() -> &'static Mutex<Option<PathBuf>> {
    REGISTRY_FILE.get_or_init(|| Mutex::new(None))
}

/// Loads the staging-path → `content://` mappings persisted by a previous run and remembers
/// where to save them, so a project reopened from File ▸ Recent still writes back on save.
pub fn set_registry_file(path: PathBuf) {
    *registry_file().lock().unwrap_or_else(PoisonError::into_inner) = Some(path.clone());
    *saf_registry().lock().unwrap_or_else(PoisonError::into_inner) = SafRegistry::load(&path);
}

fn pending_saf() -> &'static Mutex<Option<(i32, Sender<Option<SafOutcome>>)>> {
    PENDING_SAF.get_or_init(|| Mutex::new(None))
}

fn waker_slot() -> &'static Mutex<Option<egui::Context>> {
    WAKER.get_or_init(|| Mutex::new(None))
}

fn state_slot() -> &'static Mutex<JvmHandle> {
    STATE.get_or_init(|| Mutex::new(JvmHandle::default()))
}

fn wake_ui() {
    if let Some(ctx) = waker_slot().lock().unwrap_or_else(PoisonError::into_inner).clone() {
        ctx.request_repaint();
    }
}

/// Initializes the bridge with the active [`AndroidApp`]'s `JavaVM` and `Activity`.
pub fn init(app: &AndroidApp) {
    let _ = INITIALIZED.set(());
    let raw_vm = app.vm_as_ptr().cast::<jni::sys::JavaVM>();
    let raw_activity = app.activity_as_ptr() as jni::sys::jobject;
    if raw_vm.is_null() || raw_activity.is_null() {
        log::error!("AndroidApp returned null JavaVM or Activity pointer");
        return;
    }
    // SAFETY: `android-activity` guarantees `vm_as_ptr` is a valid `JavaVM*` and `activity_as_ptr`
    // is a valid unowned global reference to the live `GameActivity` for the lifetime of `app`.
    #[allow(unsafe_code)]
    let vm = unsafe { JavaVM::from_raw(raw_vm) };
    let res = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        // SAFETY: `raw_activity` is an unowned global reference valid for the lifetime of `app`.
        #[allow(unsafe_code)]
        let borrowed = unsafe { env.as_cast_raw::<Global<JObject<'static>>>(&raw_activity)? };
        let owned: Global<JObject<'static>> = env.new_global_ref(borrowed)?;
        let mut st = state_slot().lock().unwrap_or_else(PoisonError::into_inner);
        st.jvm = Some(vm.clone());
        st.activity = Some(owned);
        Ok(())
    });
    if let Err(err) = res {
        log::error!("bridge init failed: {err}");
    }
}

pub fn set_waker(ctx: egui::Context) {
    *waker_slot().lock().unwrap_or_else(PoisonError::into_inner) = Some(ctx);
}

pub fn insets() -> PhysicalInsets {
    *insets_slot().lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn take_back_pressed() -> bool {
    BACK_FLAG.swap(false, Ordering::AcqRel)
}

pub fn take_pause() -> bool {
    PAUSE_FLAG.swap(false, Ordering::AcqRel)
}

pub fn take_resume() -> bool {
    RESUME_FLAG.swap(false, Ordering::AcqRel)
}

pub fn focus_paused() -> bool {
    FOCUS_PAUSED_FLAG.load(Ordering::Acquire)
}

pub fn drain_open_intents() -> Vec<(String, String)> {
    open_queue().lock().unwrap_or_else(PoisonError::into_inner).drain(..).collect()
}

pub fn register_saf_path(local_path: String, saf_uri: String, is_tree: bool) {
    let file = registry_file().lock().unwrap_or_else(PoisonError::into_inner).clone();
    let mut reg = saf_registry().lock().unwrap_or_else(PoisonError::into_inner);
    reg.register(local_path, saf_uri, is_tree);
    if let Some(path) = file
        && let Err(err) = reg.save(&path)
    {
        log::warn!("could not persist the SAF registry: {err}");
    }
}

fn with_activity<T>(f: impl FnOnce(&mut jni::Env<'_>, &JObject<'_>) -> jni::errors::Result<T>) -> Option<T> {
    let st = state_slot().lock().unwrap_or_else(PoisonError::into_inner);
    let vm = st.jvm.clone()?;
    let act = st.activity.as_ref()?;
    let result = vm.attach_current_thread(|env| -> jni::errors::Result<T> { f(env, act.as_obj()) });
    drop(st);
    match result {
        Ok(val) => Some(val),
        Err(err) => {
            log::warn!("JNI call failed: {err}");
            None
        }
    }
}

/// Launches the Android Storage Access Framework picker and blocks the `android_main` thread
/// until `MainActivity.onActivityResult` delivers the selected local staging path or cancellation.
/// Because `android_main` runs off the Java UI thread, blocking here never deadlocks the UI.
pub fn pick_file(dialog: FileDialog) -> Option<String> {
    let req = request_for(dialog)?;
    let req_id = NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    *pending_saf().lock().unwrap_or_else(PoisonError::into_inner) = Some((req_id, tx));

    let started = with_activity(|env, act| {
        let mime = env.new_string(req.mime)?;
        let name = env.new_string(req.suggested_name)?;
        env.call_method(
            act,
            jni_str!("openSafPicker"),
            jni_sig!("(IILjava/lang/String;Ljava/lang/String;)V"),
            &[JValue::Int(req_id), JValue::Int(req.mode.as_i32()), JValue::Object(&mime), JValue::Object(&name)],
        )?;
        Ok(())
    });

    if started.is_none() {
        *pending_saf().lock().unwrap_or_else(PoisonError::into_inner) = None;
        return None;
    }

    // Wait up to 10 minutes for the user to finish picking or cancelling in the system file sheet.
    let outcome = rx.recv_timeout(Duration::from_secs(600)).ok()??;
    let local_path = outcome.local_path?;
    if let Some(uri) = outcome.saf_uri {
        register_saf_path(local_path.clone(), uri, outcome.is_tree);
    }
    Some(local_path)
}

/// Copies a locally saved staging file (or stem export directory) back out to its mapped SAF URI.
pub fn sync_saved_file(local_path: &str) {
    let Some(target) = saf_registry().lock().unwrap_or_else(PoisonError::into_inner).resolve(local_path) else {
        return;
    };
    let local_owned = local_path.to_string();
    let _ = with_activity(|env, act| {
        let j_local = env.new_string(&local_owned)?;
        let j_uri = env.new_string(&target.uri)?;
        env.call_method(
            act,
            jni_str!("writeBackToSaf"),
            jni_sig!("(Ljava/lang/String;Ljava/lang/String;Z)V"),
            &[JValue::Object(&j_local), JValue::Object(&j_uri), JValue::Bool(target.is_tree)],
        )?;
        Ok(())
    });
}

/// Moves the Android task to the background when Back is pressed with no open modal/popup.
pub fn move_task_to_back() {
    let _ = with_activity(|env, act| {
        env.call_method(act, jni_str!("moveTaskToBackSafely"), jni_sig!("()V"), &[])?;
        Ok(())
    });
}

/// Updates Android status/navigation bar icon contrast to match LoopCraft's active theme.
pub fn set_system_bar_light(light: bool) {
    let _ = with_activity(|env, act| {
        env.call_method(act, jni_str!("setSystemBarLight"), jni_sig!("(Z)V"), &[JValue::Bool(light)])?;
        Ok(())
    });
}

/// Updates Android's active mouse pointer icon (`PointerIcon.TYPE_*`).
pub fn set_pointer_icon(icon_type: i32) {
    let _ = with_activity(|env, act| {
        env.call_method(act, jni_str!("setPointerIconType"), jni_sig!("(I)V"), &[JValue::Int(icon_type)])?;
        Ok(())
    });
}

/// Reads Android's font scale and animator duration scale (reduce motion).
pub fn read_system_prefs() -> (f32, bool) {
    with_activity(|env, act| {
        let font = env.call_method(act, jni_str!("getFontScale"), jni_sig!("()F"), &[])?.f()?;
        let reduce = env.call_method(act, jni_str!("isReduceMotion"), jni_sig!("()Z"), &[])?.z()?;
        Ok((font, reduce))
    })
    .unwrap_or((1.0, false))
}

/// Queries the current display size in physical pixels `(width, height)`.
pub fn display_size_px() -> (u32, u32) {
    with_activity(|env, act| {
        let w = env.call_method(act, jni_str!("getWindowWidthPx"), jni_sig!("()I"), &[])?.i()?;
        let h = env.call_method(act, jni_str!("getWindowHeightPx"), jni_sig!("()I"), &[])?.i()?;
        Ok((w.max(0) as u32, h.max(0) as u32))
    })
    .unwrap_or((0, 0))
}

// ---------------------------------------------------------------------------
// Exported JNI callbacks invoked by `ai.storyteller.loopcraft.MainActivity`
// ---------------------------------------------------------------------------

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeSetInsets<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    left: jint,
    top: jint,
    right: jint,
    bottom: jint,
    ime_bottom: jint,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        *insets_slot().lock().unwrap_or_else(PoisonError::into_inner) = PhysicalInsets::clamped(left, top, right, bottom, ime_bottom);
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnBackPressed<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        BACK_FLAG.store(true, Ordering::Release);
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnPause<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        PAUSE_FLAG.store(true, Ordering::Release);
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnResume<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        RESUME_FLAG.store(true, Ordering::Release);
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnAudioFocusChanged<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    paused: jboolean,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        FOCUS_PAUSED_FLAG.store(paused, Ordering::Release);
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnActivityResult<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    request_id: jint,
    local_path: JString<'caller>,
    saf_uri: JString<'caller>,
    is_tree: jboolean,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let local = if local_path.is_null() { None } else { Some(local_path.try_to_string(env)?) };
        let uri = if saf_uri.is_null() { None } else { Some(saf_uri.try_to_string(env)?) };
        let outcome = local.map(|local_path| SafOutcome { local_path: Some(local_path), saf_uri: uri, is_tree });
        let mut slot = pending_saf().lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|(id, _)| *id == request_id)
            && let Some((_, tx)) = slot.take()
        {
            let _ = tx.send(outcome);
        }
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnOpenIntent<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    local_path: JString<'caller>,
    saf_uri: JString<'caller>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        if local_path.is_null() {
            return Ok(());
        }
        let local = local_path.try_to_string(env)?;
        let uri = if saf_uri.is_null() { String::new() } else { saf_uri.try_to_string(env)? };
        open_queue().lock().unwrap_or_else(PoisonError::into_inner).push_back((local, uri));
        wake_ui();
        Ok(())
    })
    .resolve::<LogErrorAndDefault>();
}

#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_ai_storyteller_loopcraft_MainActivity_nativeOnMouseEvent<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    action: jint,
    x: jfloat,
    y: jfloat,
    action_button: jint,
    button_state: jint,
    scroll_x: jfloat,
    scroll_y: jfloat,
    meta_state: jint,
) {
    let event = RawMouseEvent { action, x, y, action_button, button_state, scroll_x, scroll_y, meta_state };
    {
        let mut q = mouse_queue().lock().unwrap_or_else(PoisonError::into_inner);
        if q.back().is_some_and(|back| event.can_coalesce_with(back)) {
            if let Some(back) = q.back_mut() {
                *back = event;
            }
        } else {
            if q.len() >= MAX_QUEUED_MOUSE_EVENTS {
                let _ = q.pop_front();
            }
            q.push_back(event);
        }
    }
    wake_ui();
}
