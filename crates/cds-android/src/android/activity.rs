//! The launcher activity: the framework's `android.app.NativeActivity`, entered through
//! `ANativeActivity_onCreate` (manifest meta-data `android.app.lib_name` = `cds_android`).
//!
//! It has no UI yet. It starts the service, hands a `cds://pair?...` link to the core, asks for
//! POST_NOTIFICATIONS once, shows a toast and finishes. When nothing needs asking it finishes
//! inside onCreate, so its (black) window never shows.
//!
//! The NativeActivity glue is written here directly (about what android-activity's
//! native-activity backend does, minus its app thread, looper pipe and dependencies): every
//! callback runs on the main thread with `activity.env`, which is valid there.
//!
//! NativeActivity has no onNewIntent callback, so a pairing link that arrives while the
//! activity is still up (only possible while the permission dialog shows) is not seen. With
//! launchMode singleTask and the activity finishing at once, links otherwise always arrive
//! through onCreate.

use std::ffi::{c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};

use jni::errors::Result;
use jni::objects::{JObject, JObjectArray, JString};
use jni::vm::JavaVM;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use super::app;
use super::jni_util::{LogAndClear, attempt};
use super::logger;
use crate::core;
use crate::launch::{PermissionFlow, is_pair_uri};

const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
const PERMISSION_REQUEST: i32 = 1;
// android.widget.Toast.LENGTH_SHORT
const LENGTH_SHORT: i32 = 0;

/// `ANativeActivity` from the NDK's android/native_activity.h.
#[repr(C)]
pub struct ANativeActivity {
    callbacks: *mut Callbacks,
    vm: *mut jni::sys::JavaVM,
    env: *mut jni::sys::JNIEnv,
    /// The NativeActivity object (a global ref owned by the framework).
    clazz: jni::sys::jobject,
    internal_data_path: *const c_char,
    external_data_path: *const c_char,
    sdk_version: i32,
    instance: *mut c_void,
    asset_manager: *mut c_void,
    obb_path: *const c_char,
}

type Cb = Option<unsafe extern "C" fn(*mut ANativeActivity)>;
type CbPtr = Option<unsafe extern "C" fn(*mut ANativeActivity, *mut c_void)>;

/// `ANativeActivityCallbacks`; the framework zeroes it before onCreate.
#[repr(C)]
struct Callbacks {
    on_start: Cb,
    on_resume: Cb,
    on_save_instance_state: Option<unsafe extern "C" fn(*mut ANativeActivity, *mut usize) -> *mut c_void>,
    on_pause: Cb,
    on_stop: Cb,
    on_destroy: Cb,
    on_window_focus_changed: Option<unsafe extern "C" fn(*mut ANativeActivity, c_int)>,
    on_native_window_created: CbPtr,
    on_native_window_resized: CbPtr,
    on_native_window_redraw_needed: CbPtr,
    on_native_window_destroyed: CbPtr,
    on_input_queue_created: CbPtr,
    on_input_queue_destroyed: CbPtr,
    on_content_rect_changed: Option<unsafe extern "C" fn(*mut ANativeActivity, *const c_void)>,
    on_configuration_changed: Cb,
    on_low_memory: Cb,
}

type LooperCallback = unsafe extern "C" fn(fd: c_int, events: c_int, data: *mut c_void) -> c_int;

#[link(name = "android")]
unsafe extern "C" {
    fn ALooper_forThread() -> *mut c_void;
    fn AInputQueue_attachLooper(
        queue: *mut c_void,
        looper: *mut c_void,
        ident: c_int,
        callback: Option<LooperCallback>,
        data: *mut c_void,
    );
    fn AInputQueue_detachLooper(queue: *mut c_void);
    fn AInputQueue_getEvent(queue: *mut c_void, out_event: *mut *mut c_void) -> i32;
    fn AInputQueue_preDispatchEvent(queue: *mut c_void, event: *mut c_void) -> i32;
    fn AInputQueue_finishEvent(queue: *mut c_void, event: *mut c_void, handled: c_int);
}

/// Per-activity state, boxed in `ANativeActivity.instance`.
#[derive(Default)]
struct State {
    permission: PermissionFlow,
}

/// Entry point NativeActivity looks up after dlopening the library.
///
/// # Safety
/// Called by the framework on the main thread with a valid `ANativeActivity`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ANativeActivity_onCreate(
    activity: *mut ANativeActivity,
    _saved_state: *mut c_void,
    _saved_state_size: usize,
) {
    // Nothing may unwind into the framework. (With panic = "abort", a panic aborts anyway.)
    let _ = catch_unwind(AssertUnwindSafe(|| {
        logger::init();
        // SAFETY: the framework passes a valid activity whose fields are set.
        let a = unsafe { &mut *activity };
        // SAFETY: `vm` is the process's JavaVM. NativeActivity doesn't run JNI_OnLoad.
        unsafe { JavaVM::from_raw(a.vm) };
        // SAFETY: `callbacks` points at the framework's zeroed callback table.
        let cb = unsafe { &mut *a.callbacks };
        cb.on_resume = Some(on_resume);
        cb.on_pause = Some(on_pause);
        cb.on_destroy = Some(on_destroy);
        cb.on_window_focus_changed = Some(on_window_focus_changed);
        cb.on_input_queue_created = Some(on_input_queue_created);
        cb.on_input_queue_destroyed = Some(on_input_queue_destroyed);
        let mut state = Box::new(State::default());
        with_activity(activity, "activity: onCreate", |env, this| on_create(env, this, &mut state));
        a.instance = Box::into_raw(state).cast();
    }));
}

fn on_create(env: &mut Env, this: &JObject, state: &mut State) -> Result<()> {
    app::init(env, this)?;
    let uri = attempt(env, "activity: read intent", |env| intent_data(env, this)).flatten();
    let pairing = uri.as_deref().is_some_and(is_pair_uri);
    if pairing {
        core::on_pair_uri(uri.unwrap_or_default());
    }
    let _ = attempt(env, "activity: start service", app::start_service);
    let granted = attempt(env, "activity: check permission", |env| notifications_allowed(env, this));
    let message = if pairing {
        "cds: pairing link received"
    } else if app::files_dir().is_some_and(core::is_paired) {
        "cds is running"
    } else {
        "cds is running, not paired yet"
    };
    let _ = attempt(env, "activity: toast", |env| toast(env, message));
    if granted == Some(false)
        && attempt(env, "activity: request permission", |env| request_notifications(env, this)).is_some()
    {
        // Finish once the dialog closes (see on_resume / on_window_focus_changed).
        state.permission.asked();
        return Ok(());
    }
    state.permission.done();
    finish(env, this)
}

unsafe extern "C" fn on_pause(activity: *mut ANativeActivity) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(state) = unsafe { state(activity) } {
            state.permission.on_leave();
        }
    }));
}

unsafe extern "C" fn on_resume(activity: *mut ANativeActivity) {
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe { returned(activity) }));
}

unsafe extern "C" fn on_window_focus_changed(activity: *mut ANativeActivity, has_focus: c_int) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if has_focus != 0 {
            unsafe { returned(activity) };
        } else if let Some(state) = unsafe { state(activity) } {
            state.permission.on_leave();
        }
    }));
}

/// The activity is back in front; if that's after the permission dialog, check and finish.
unsafe fn returned(activity: *mut ANativeActivity) {
    let Some(state) = (unsafe { state(activity) }) else { return };
    if !state.permission.on_return() {
        return;
    }
    with_activity(activity, "activity: after permission", |env, this| {
        if attempt(env, "activity: check permission", |env| notifications_allowed(env, this)) == Some(true) {
            log::info!("activity: notifications allowed");
            // The service may have posted its notification while it wasn't allowed to show.
            core::refresh_status();
        } else {
            log::info!("activity: notifications not allowed");
        }
        finish(env, this)
    });
}

unsafe extern "C" fn on_destroy(activity: *mut ANativeActivity) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: main thread; `instance` is ours, from Box::into_raw in onCreate.
        let a = unsafe { &mut *activity };
        if !a.instance.is_null() {
            drop(unsafe { Box::from_raw(a.instance.cast::<State>()) });
            a.instance = std::ptr::null_mut();
        }
    }));
}

/// Input events must be consumed, or touching the window while it has focus ends in an ANR.
/// The activity has nothing to do with them, so they go back unhandled (Back still works).
unsafe extern "C" fn on_input_queue_created(_activity: *mut ANativeActivity, queue: *mut c_void) {
    // SAFETY: main thread, which has a looper; the queue is valid until destroyed.
    unsafe { AInputQueue_attachLooper(queue, ALooper_forThread(), 1, Some(drain_input), queue) };
}

unsafe extern "C" fn on_input_queue_destroyed(_activity: *mut ANativeActivity, queue: *mut c_void) {
    // SAFETY: the queue is still valid during this callback.
    unsafe { AInputQueue_detachLooper(queue) };
}

unsafe extern "C" fn drain_input(_fd: c_int, _events: c_int, queue: *mut c_void) -> c_int {
    let mut event = std::ptr::null_mut();
    // SAFETY: `queue` is the attached queue passed as callback data.
    unsafe {
        while AInputQueue_getEvent(queue, &mut event) >= 0 {
            if AInputQueue_preDispatchEvent(queue, event) != 0 {
                continue;
            }
            AInputQueue_finishEvent(queue, event, 0);
        }
    }
    1 // keep receiving
}

/// The activity's state, if onCreate stored one.
///
/// # Safety
/// Main thread only, with the framework's activity pointer.
unsafe fn state<'a>(activity: *mut ANativeActivity) -> Option<&'a mut State> {
    unsafe { (*activity).instance.cast::<State>().as_mut() }
}

/// Runs `f` with the main thread's env and the activity object in a fresh local frame; errors
/// and panics are logged, and Java exceptions cleared.
fn with_activity(
    activity: *mut ANativeActivity,
    context: &'static str,
    f: impl FnOnce(&mut Env, &JObject) -> Result<()>,
) {
    // SAFETY: called from a NativeActivity callback, on the main thread, whose env this is.
    let (raw_env, clazz) = unsafe { ((*activity).env, (*activity).clazz) };
    let mut env = unsafe { EnvUnowned::from_raw(raw_env) };
    env.with_env(|env| -> Result<()> {
        env.with_local_frame(16, |env| {
            // SAFETY: `clazz` is a live global ref the framework holds for the activity's life;
            // JObject never deletes what it wraps.
            let this = unsafe { JObject::from_raw(env, clazz) };
            f(env, &this)
        })
    })
    .resolve_with::<LogAndClear, _>(|| context)
}

/// The launching intent's data URI as a string, if any.
fn intent_data(env: &mut Env, this: &JObject) -> Result<Option<String>> {
    let intent = env.call_method(this, jni_str!("getIntent"), jni_sig!("()Landroid/content/Intent;"), &[])?.l()?;
    if intent.is_null() {
        return Ok(None);
    }
    let data = env.call_method(&intent, jni_str!("getData"), jni_sig!("()Landroid/net/Uri;"), &[])?.l()?;
    if data.is_null() {
        return Ok(None);
    }
    let s = env.call_method(&data, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    Ok(Some(env.cast_local::<JString>(s)?.try_to_string(env)?))
}

fn notifications_allowed(env: &mut Env, this: &JObject) -> Result<bool> {
    let name = env.new_string(POST_NOTIFICATIONS)?;
    let result = env
        .call_method(this, jni_str!("checkSelfPermission"), jni_sig!("(Ljava/lang/String;)I"), &[(&name).into()])?
        .i()?;
    Ok(result == 0) // PackageManager.PERMISSION_GRANTED
}

fn request_notifications(env: &mut Env, this: &JObject) -> Result<()> {
    let name = env.new_string(POST_NOTIFICATIONS)?;
    let names = JObjectArray::<JString>::new(env, 1, &name)?;
    env.call_method(
        this,
        jni_str!("requestPermissions"),
        jni_sig!("([Ljava/lang/String;I)V"),
        &[(&names).into(), JValue::Int(PERMISSION_REQUEST)],
    )?;
    log::info!("activity: asked for notifications");
    Ok(())
}

fn toast(env: &mut Env, text: &str) -> Result<()> {
    let app = app::get().ok_or(jni::errors::Error::NullPtr("app not initialized"))?;
    let text = env.new_string(text)?;
    let toast = env
        .call_static_method(
            jni_str!("android/widget/Toast"),
            jni_str!("makeText"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/CharSequence;I)Landroid/widget/Toast;"),
            &[app.context().into(), (&text).into(), JValue::Int(LENGTH_SHORT)],
        )?
        .l()?;
    env.call_method(&toast, jni_str!("show"), jni_sig!("()V"), &[])?;
    Ok(())
}

fn finish(env: &mut Env, this: &JObject) -> Result<()> {
    env.call_method(this, jni_str!("finish"), jni_sig!("()V"), &[])?;
    Ok(())
}
