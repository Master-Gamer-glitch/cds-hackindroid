//! The launcher activity: the framework's `android.app.NativeActivity`, entered through
//! `ANativeActivity_onCreate` (manifest meta-data `android.app.lib_name` = `cds_android`).
//!
//! It has no UI yet. It starts the service, hands a `cds://pair?...` link to the core, asks for
//! POST_NOTIFICATIONS once, shows a toast and finishes. Its window is transparent.
//!
//! The same code runs `ClipActivity` (a NativeActivity subclass dexgen generates, opened by the
//! "Send clipboard" tile and notification action): it waits for window focus, sends the
//! clipboard to the Mac (see clipboard.rs), shows the outcome and finishes. Which one runs is
//! told by the component's class, not the intent, so other apps can't pick the mode.
//! `ShareActivity`, another subclass, is the "Share > cds" target: it sends the shared text or
//! image to the Mac from onCreate and finishes.
//! The launcher also sends the clipboard when it gets focus, if the Mac doesn't have it yet.
//!
//! Pairing links come from the launching intent or, because a camera app may not open a
//! custom-scheme link from a QR code, from the clipboard: each time the window gains focus
//! (Android only lets the focused app read the clipboard) the activity reads the clipboard
//! once, and if it holds a pairing link, takes it and clears the clip. Any app can open such a
//! link, so the activity first asks: "Pair with <name>?", with the code `cds pair` prints on
//! the Mac and, if another Mac is paired, which one it replaces. Only Pair hands the link to
//! the core; the activity finishes when the dialog closes. With no link from the intent it
//! waits for focus to read the clipboard.
//!
//! The NativeActivity glue is written here directly (about what android-activity's
//! native-activity backend does, minus its app thread, looper pipe and dependencies): every
//! callback runs on the main thread with `activity.env`, which is valid there.
//!
//! NativeActivity has no onNewIntent callback, so a pairing link that arrives while the
//! activity is still up (while the permission dialog shows, or while it waits for focus behind
//! the lock screen) is not seen. With launchMode singleTask and the activity finishing at
//! once, links otherwise always arrive through onCreate.

use std::ffi::{c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;

use jni::errors::Result;
use jni::objects::{JObject, JObjectArray, JString};
use jni::refs::Global;
use jni::vm::JavaVM;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use super::clipboard::{self, Read};
use super::jni_util::{LogAndClear, attempt};
use super::{app, logger, proxy, ui};
use crate::clip::Outcome;
use crate::launch::{CANCEL_BUTTON, PAIR_BUTTON, PairPrompt, PermissionFlow, is_pair_uri};
use crate::{core, link, store};

const CLIP_ACTIVITY: &str = "org.hackindroid.cds.ClipActivity";
const SHARE_ACTIVITY: &str = "org.hackindroid.cds.ShareActivity";

const POST_NOTIFICATIONS: &str = "android.permission.POST_NOTIFICATIONS";
const PERMISSION_REQUEST: i32 = 1;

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

/// Which activity this is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    /// The launcher (android.app.NativeActivity).
    #[default]
    Launcher,
    /// ClipActivity: send the clipboard and finish.
    Clipboard,
    /// ShareActivity: send what was shared (ACTION_SEND) and finish.
    Share,
}

/// Per-activity state, boxed in `ANativeActivity.instance`.
#[derive(Default)]
struct State {
    mode: Mode,
    permission: PermissionFlow,
    /// A pairing link came (from the intent or the clipboard): the clipboard isn't read again.
    linked: bool,
    /// The "Pair with ...?" dialog, while it shows. It finishes the activity when it closes.
    asking: Option<Global<JObject<'static>>>,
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
    state.mode = attempt(env, "activity: component", |env| mode(env, this)).unwrap_or_default();
    if state.mode != Mode::Launcher {
        log::info!("activity: {:?}", state.mode);
        // The link may not be running (the user stopped the app, say); it can't connect before
        // this activity is done, but the next send then works.
        if app::files_dir().is_some_and(core::is_paired) {
            let _ = attempt(env, "activity: start service", app::start_service);
        }
        if state.mode == Mode::Share {
            // A share needs no focus: the content comes with the intent.
            let read = attempt(env, "activity: read share", |env| {
                let intent =
                    env.call_method(this, jni_str!("getIntent"), jni_sig!("()Landroid/content/Intent;"), &[])?.l()?;
                if intent.is_null() {
                    return Ok(Read::Skip(Outcome::Empty));
                }
                clipboard::read_share(env, this, &intent)
            });
            clipboard::submit(read.unwrap_or(Read::Skip(Outcome::Failed)), |outcome| clipboard::tell(&outcome));
            return finish(env, this);
        }
        // Wait for window focus to read the clipboard.
        return Ok(());
    }
    let uri = attempt(env, "activity: read intent", |env| intent_data(env, this)).flatten();
    if let Some(uri) = uri.filter(|u| is_pair_uri(u)) {
        state.linked = true;
        ask_to_pair(env, this, state, uri);
    }
    let _ = attempt(env, "activity: start service", app::start_service);
    let granted = attempt(env, "activity: check permission", |env| notifications_allowed(env, this));
    if granted == Some(false)
        && attempt(env, "activity: request permission", |env| request_notifications(env, this)).is_some()
    {
        // Finish once the dialog closes (see on_window_focus_changed).
        state.permission.asked();
        return Ok(());
    }
    state.permission.done();
    if state.linked && state.asking.is_none() {
        return finish(env, this);
    }
    // Finish once the window has focus and the clipboard has been looked at.
    Ok(())
}

/// The window gained focus: look at the clipboard once, then finish unless the permission
/// dialog is still to come.
fn on_focus(env: &mut Env, this: &JObject, state: &mut State) -> Result<()> {
    if state.mode == Mode::Clipboard {
        let read = attempt(env, "activity: read clipboard", |env| clipboard::read(env, this));
        clipboard::submit(read.unwrap_or(Read::Skip(Outcome::Failed)), |outcome| clipboard::tell(&outcome));
        return finish(env, this);
    }
    let mut read = None;
    if !state.linked {
        read = attempt(env, "activity: read clipboard", |env| clipboard::read(env, this));
        let text = match &read {
            Some(Read::Text(text)) => Some(text.clone()),
            // A link copied on the Mac arrives through the universal clipboard.
            Some(Read::Skip(Outcome::Already(_))) => {
                attempt(env, "activity: read clipboard text", |env| clipboard::text(env, this)).flatten()
            }
            _ => None,
        };
        if let Some(text) = text
            && is_pair_uri(text.trim())
        {
            // The single-use link isn't left around, or sent to the Mac.
            log::info!("activity: pairing link on the clipboard");
            let _ = attempt(env, "activity: clear clipboard", |env| clipboard::clear(env, this));
            state.linked = true;
            read = None;
            ask_to_pair(env, this, state, text.trim().to_string());
        }
    }
    if state.permission.on_return() {
        if attempt(env, "activity: check permission", |env| notifications_allowed(env, this)) == Some(true) {
            log::info!("activity: notifications allowed");
            // The service may have posted its notification while it wasn't allowed to show.
            core::refresh_status();
        } else {
            log::info!("activity: notifications not allowed");
        }
    }
    if state.permission != PermissionFlow::Done || state.asking.is_some() {
        // Focus came before the permission dialog showed, or the pairing dialog is up (it
        // finishes the activity when it closes).
        return Ok(());
    }
    if !state.linked {
        if !app::files_dir().is_some_and(core::is_paired) {
            let message = "cds is running, not paired yet. Run cds pair on the Mac.";
            let _ = attempt(env, "activity: toast", |env| ui::show(env, message));
        } else if let Some(read @ (Read::Text(_) | Read::Image { .. })) = read {
            // Sent if the Mac doesn't have it yet; the toast says which.
            clipboard::submit(read, |outcome| match outcome {
                Outcome::Sent(mac) => ui::toast(&format!("cds is running. Sent the clipboard to {mac}.")),
                _ => ui::toast("cds is running"),
            });
        } else {
            let _ = attempt(env, "activity: toast", |env| ui::show(env, "cds is running"));
        }
    }
    finish(env, this)
}

/// The activity's mode, from its component's class.
fn mode(env: &mut Env, this: &JObject) -> Result<Mode> {
    let component =
        env.call_method(this, jni_str!("getComponentName"), jni_sig!("()Landroid/content/ComponentName;"), &[])?.l()?;
    let class = env.call_method(&component, jni_str!("getClassName"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    Ok(match clipboard::to_string(env, &class)?.as_deref() {
        Some(CLIP_ACTIVITY) => Mode::Clipboard,
        Some(SHARE_ACTIVITY) => Mode::Share,
        _ => Mode::Launcher,
    })
}

unsafe extern "C" fn on_pause(activity: *mut ANativeActivity) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Some(state) = unsafe { state(activity) } {
            state.permission.on_leave();
        }
    }));
}

unsafe extern "C" fn on_window_focus_changed(activity: *mut ANativeActivity, has_focus: c_int) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(state) = (unsafe { state(activity) }) else { return };
        if has_focus == 0 {
            state.permission.on_leave();
            return;
        }
        with_activity(activity, "activity: focus", |env, this| on_focus(env, this, state));
    }));
}

unsafe extern "C" fn on_destroy(activity: *mut ANativeActivity) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: main thread; `instance` is ours, from Box::into_raw in onCreate.
        let a = unsafe { &mut *activity };
        if !a.instance.is_null() {
            let state = unsafe { Box::from_raw(a.instance.cast::<State>()) };
            a.instance = std::ptr::null_mut();
            if let Some(dialog) = state.asking {
                // Its window goes with the activity's; dismissing it also releases its listeners.
                with_activity(activity, "activity: dismiss dialog", |env, _| {
                    env.call_method(&dialog, jni_str!("dismiss"), jni_sig!("()V"), &[])?;
                    Ok(())
                });
            }
        }
    }));
}

/// Asks "Pair with <name>?" for the pairing link `uri`. Pair hands the link to the core (which
/// shows "Pairing with ..." and the outcome as toasts); either way the activity finishes when
/// the dialog closes. A link that doesn't parse only gets a toast.
fn ask_to_pair(env: &mut Env, this: &JObject, state: &mut State, uri: String) {
    let parsed = match cds_proto::parse_pair_uri(&uri) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("activity: {e}");
            let _ = attempt(env, "activity: toast", |env| ui::show(env, link::BAD_LINK));
            return;
        }
    };
    let current = app::files_dir().and_then(store::load_mac);
    let prompt = PairPrompt::new(&parsed.name, &parsed.key, current.as_ref().map(|m| (&m.key, m.name.as_str())));
    log::info!("activity: asking to pair with {:?} ({})", parsed.name, parsed.key.fingerprint());
    match attempt(env, "activity: pairing dialog", |env| show_pair_dialog(env, this, &prompt, uri)) {
        Some(dialog) => state.asking = Some(dialog),
        // Without the dialog there is no pairing: the link is dropped.
        None => {
            let _ = attempt(env, "activity: toast", |env| ui::show(env, "Couldn't show the pairing question."));
        }
    }
}

/// Shows the dialog and returns it. Its listeners are proxies: Pair sends `uri` to the core;
/// closing it any way (Pair, Cancel, Back) releases both proxies and finishes the activity.
fn show_pair_dialog(env: &mut Env, this: &JObject, prompt: &PairPrompt, uri: String) -> Result<Global<JObject<'static>>> {
    env.with_local_frame(32, |env| {
        let uri = Mutex::new(Some(uri));
        let on_click = env.find_class(jni_str!("android/content/DialogInterface$OnClickListener"))?;
        let pair = proxy::proxy(env, &on_click, move |_env, _call| {
            if let Some(uri) = uri.lock().unwrap_or_else(|e| e.into_inner()).take() {
                core::on_pair_uri(uri);
            }
            Ok(JObject::null())
        })?;
        let pair_ref = env.new_global_ref(&pair)?;
        let activity = env.new_global_ref(this)?;
        let on_dismiss = env.find_class(jni_str!("android/content/DialogInterface$OnDismissListener"))?;
        let dismissed = proxy::proxy(env, &on_dismiss, move |env, call| {
            proxy::release(env, call.proxy)?;
            proxy::release(env, &pair_ref)?;
            log::info!("activity: pairing dialog closed");
            // The notification permission may have been granted meanwhile.
            core::refresh_status();
            env.call_method(&activity, jni_str!("finish"), jni_sig!("()V"), &[])?;
            Ok(JObject::null())
        });
        let dismissed = match dismissed {
            Ok(d) => d,
            Err(e) => {
                let _ = proxy::release(env, &pair);
                return Err(e);
            }
        };
        let built = build_pair_dialog(env, this, prompt, &pair, &dismissed);
        let dialog = match built {
            Ok(d) => d,
            Err(e) => {
                super::jni_util::log_error(env, "activity: building the pairing dialog", e);
                let _ = proxy::release(env, &pair);
                let _ = proxy::release(env, &dismissed);
                return Err(jni::errors::Error::NullPtr("no pairing dialog"));
            }
        };
        env.new_global_ref(&dialog)
    })
}

fn build_pair_dialog<'local>(
    env: &mut Env<'local>,
    this: &JObject,
    prompt: &PairPrompt,
    pair: &JObject,
    dismissed: &JObject,
) -> Result<JObject<'local>> {
    let theme = dialog_theme(env, this)?;
    let builder = env.new_object(
        jni_str!("android/app/AlertDialog$Builder"),
        jni_sig!("(Landroid/content/Context;I)V"),
        &[this.into(), JValue::Int(theme)],
    )?;
    let title = env.new_string(&prompt.title)?;
    let message = env.new_string(&prompt.message)?;
    let pair_text = env.new_string(PAIR_BUTTON)?;
    let cancel_text = env.new_string(CANCEL_BUTTON)?;
    let text = jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/AlertDialog$Builder;");
    env.call_method(&builder, jni_str!("setTitle"), &text, &[(&title).into()])?;
    env.call_method(&builder, jni_str!("setMessage"), &text, &[(&message).into()])?;
    let button = jni_sig!(
        "(Ljava/lang/CharSequence;Landroid/content/DialogInterface$OnClickListener;)Landroid/app/AlertDialog$Builder;"
    );
    env.call_method(&builder, jni_str!("setPositiveButton"), &button, &[(&pair_text).into(), pair.into()])?;
    // Cancel just closes the dialog.
    env.call_method(&builder, jni_str!("setNegativeButton"), &button, &[(&cancel_text).into(), (&JObject::null()).into()])?;
    env.call_method(
        &builder,
        jni_str!("setOnDismissListener"),
        jni_sig!("(Landroid/content/DialogInterface$OnDismissListener;)Landroid/app/AlertDialog$Builder;"),
        &[dismissed.into()],
    )?;
    let dialog = env.call_method(&builder, jni_str!("create"), jni_sig!("()Landroid/app/AlertDialog;"), &[])?.l()?;
    // A stray tap on the transparent activity around it shouldn't answer; Back still cancels.
    env.call_method(&dialog, jni_str!("setCanceledOnTouchOutside"), jni_sig!("(Z)V"), &[JValue::Bool(false)])?;
    env.call_method(&dialog, jni_str!("show"), jni_sig!("()V"), &[])?;
    Ok(dialog)
}

/// The device's alert dialog theme, light or dark as the system is (the activity's own theme
/// is an old translucent one).
fn dialog_theme(env: &mut Env, this: &JObject) -> Result<i32> {
    let resources = env.call_method(this, jni_str!("getResources"), jni_sig!("()Landroid/content/res/Resources;"), &[])?.l()?;
    let config = env
        .call_method(&resources, jni_str!("getConfiguration"), jni_sig!("()Landroid/content/res/Configuration;"), &[])?
        .l()?;
    let ui_mode = env.get_field(&config, jni_str!("uiMode"), jni_sig!("I"))?.i()?;
    // Configuration.UI_MODE_NIGHT_MASK, UI_MODE_NIGHT_YES
    let night = ui_mode & 0x30 == 0x20;
    let style = jni_str!("android/R$style");
    let theme = if night {
        env.get_static_field(style, jni_str!("Theme_DeviceDefault_Dialog_Alert"), jni_sig!("I"))?
    } else {
        env.get_static_field(style, jni_str!("Theme_DeviceDefault_Light_Dialog_Alert"), jni_sig!("I"))?
    };
    theme.i()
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

fn finish(env: &mut Env, this: &JObject) -> Result<()> {
    env.call_method(this, jni_str!("finish"), jni_sig!("()V"), &[])?;
    Ok(())
}
