//! `org.hackindroid.cds.CdsService`: the foreground service that keeps the core running with
//! the app closed. It runs the link to the Mac (crate::link) and its notification shows the
//! link's state. Clips from the Mac go on the clipboard (crate::clip); while connected, the
//! notification has a "Send clipboard" action.

use jni::errors::Result;
use jni::objects::JObject;
use jni::sys::jint;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use cds_proto::{Envelope, Hello};

use super::jni_util::{LogAndClear, attempt, log_error};
use super::wifi::MulticastLock;
use super::clipboard::{self, Clipboard};
use super::{app, net, ui};
use crate::core::{self, Session, Status, Stop};
use crate::{clip, link, store};

const CHANNEL_ID: &str = "cds";
const CHANNEL_NAME: &str = "Connection";
const NOTIFICATION_ID: jint = 1;
// android.app.NotificationManager.IMPORTANCE_LOW: no sound, no peeking.
const IMPORTANCE_LOW: jint = 2;
// android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
const FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE: jint = 0x10;
// android.app.Service.START_STICKY
const START_STICKY: jint = 1;
// android.app.Notification.FOREGROUND_SERVICE_IMMEDIATE
const FOREGROUND_SERVICE_IMMEDIATE: jint = 1;

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_CdsService_onCreate<'caller>(
    mut env: EnvUnowned<'caller>,
    this: JObject<'caller>,
) {
    env.with_env(|env| -> Result<()> {
        // Even if this fails, startForeground below must still run or Android kills the app.
        if let Err(e) = app::init(env, &this) {
            log_error(env, "CdsService: init", e);
        }
        if !matches!(core::status(), Status::Connected(_)) {
            // The link sets the status once it runs; until then, show what is stored.
            let mac = app::files_dir().and_then(store::load_mac);
            core::set_status(mac.map_or(Status::NotPaired, |m| Status::Waiting(m.name)));
        }
        let _ = attempt(env, "CdsService: notification channel", |env| create_channel(env, &this));
        // Android kills the app if startForeground doesn't follow startForegroundService
        // within seconds, so do it right here on the main thread, whatever else failed.
        if !start_foreground(env, &this) {
            return Ok(());
        }
        core::start_work(run);
        let _ = attempt(env, "CdsService: network callback", net::register);
        log::info!("service: created");
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "CdsService.onCreate")
}

/// Calls startForeground with the status notification (or, if building that fails, a bare
/// one: the call itself must happen). Returns whether the service is now in the foreground.
///
/// If startForeground throws, stopping the service is only safe when the system has already
/// dropped its "must call startForeground" mark, or stopSelf crashes the app ("did not then
/// call Service.startForeground()"). AOSP's ActiveServices.setServiceForegroundInnerLocked
/// drops it before it refuses with ServiceStartNotAllowedException (for example
/// ForegroundServiceStartNotAllowedException) or SecurityException (an app op; the one for a
/// missing FOREGROUND_SERVICE permission comes earlier, but the manifest has it), and not
/// before its argument checks (IllegalArgumentException). So the service stops itself only after the
/// former; after anything else, stopping can't help and it is left to the system.
fn start_foreground(env: &mut Env, this: &JObject) -> bool {
    let started: Result<()> = env.with_local_frame(8, |env| {
        let notification = match notification(env, this, &core::status()) {
            Ok(n) => n,
            Err(e) => {
                log_error(env, "CdsService: notification", e);
                bare_notification(env, this)?
            }
        };
        env.call_method(
            this,
            jni_str!("startForeground"),
            jni_sig!("(ILandroid/app/Notification;I)V"),
            &[JValue::Int(NOTIFICATION_ID), (&notification).into(), JValue::Int(FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)],
        )?;
        Ok(())
    });
    let Err(e) = started else { return true };
    let refused = match env.exception_catch() {
        Err(jni::errors::Error::CaughtJavaException { exception, name, msg, .. }) => {
            log::error!("CdsService: startForeground: {name}: {msg}");
            let is = |env: &mut Env, class| env.is_instance_of(&exception, class).unwrap_or(false);
            is(env, jni_str!("android/app/ServiceStartNotAllowedException"))
                || is(env, jni_str!("java/lang/SecurityException"))
        }
        _ => {
            log::error!("CdsService: startForeground: {e}");
            false
        }
    };
    if refused {
        // Not allowed to run in the foreground now: run nothing.
        let _ = attempt(env, "CdsService: stopSelf", |env| {
            env.call_method(this, jni_str!("stopSelf"), jni_sig!("()V"), &[])?;
            Ok(())
        });
    }
    false
}

/// The least notification startForeground takes: the channel and the icon.
fn bare_notification<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    let icon = env
        .get_static_field(jni_str!("android/R$drawable"), jni_str!("stat_sys_data_bluetooth"), jni_sig!("I"))?
        .i()?;
    let channel = env.new_string(CHANNEL_ID)?;
    let builder = env.new_object(
        jni_str!("android/app/Notification$Builder"),
        jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
        &[context.into(), (&channel).into()],
    )?;
    env.call_method(&builder, jni_str!("setSmallIcon"), jni_sig!("(I)Landroid/app/Notification$Builder;"), &[JValue::Int(icon)])?;
    env.call_method(&builder, jni_str!("build"), jni_sig!("()Landroid/app/Notification;"), &[])?.l()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_CdsService_onStartCommand<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _intent: JObject<'caller>,
    _flags: jint,
    _start_id: jint,
) -> jint {
    // Restart after the system kills the process for memory; the intent may then be null.
    START_STICKY
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_CdsService_onBind<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _intent: JObject<'caller>,
) -> JObject<'caller> {
    JObject::null()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_CdsService_onDestroy<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
) {
    env.with_env(|env| -> Result<()> {
        let _ = attempt(env, "CdsService: network callback", net::unregister);
        core::stop_work();
        log::info!("service: destroyed");
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "CdsService.onDestroy")
}

/// The service's work on the core thread: the link to the Mac, and the notification kept in
/// step with its status.
async fn run(stop: Stop) {
    // Notifications and the clipboard first: they subscribe to the status and the Mac's
    // messages before the link first sets or publishes any.
    clip::set_release(clipboard::purge);
    tokio::join!(notifications(stop.clone()), clip::receive(Clipboard, stop.clone()), run_link(stop));
}

async fn run_link(mut stop: Stop) {
    let Some(app) = app::get() else { return };
    let cfg = link::Config {
        dir: app.files_dir().to_path_buf(),
        hello: Hello {
            name: app.device_name().into(),
            platform: cds_proto::Platform::Android,
            version: env!("CARGO_PKG_VERSION").into(),
            caps: vec![clip::CAP.into()],
        },
        mdns: true,
    };
    let mut inbox = tokio::select! {
        inbox = core::inbox() => inbox,
        _ = stop.wait() => return,
    };
    link::run(cfg, Phone, &mut inbox, &mut stop).await;
}

/// What the link reaches on the phone.
struct Phone;

impl link::Platform for Phone {
    fn set_status(&self, status: Status) {
        core::set_status(status);
    }

    fn set_session(&self, session: Option<Session>) {
        core::set_session(session);
    }

    fn received(&self, envelope: Envelope) {
        core::publish(envelope);
    }

    fn toast(&self, text: &str) {
        ui::toast(text);
    }

    fn multicast_lock(&self) -> Box<dyn Send> {
        match app::with_env(|env| MulticastLock::acquire(env, "cds")) {
            Ok(lock) => Box::new(lock),
            Err(e) => {
                log::warn!("service: no multicast lock, mDNS may miss the Mac: {e}");
                Box::new(())
            }
        }
    }
}

async fn notifications(mut stop: Stop) {
    let mut status = core::watch_status();
    status.mark_unchanged();
    loop {
        tokio::select! {
            // Stop first: no notification may be posted once the service is gone.
            biased;
            _ = stop.wait() => break,
            changed = status.changed() => {
                if changed.is_err() {
                    break;
                }
                let current = status.borrow_and_update().clone();
                if let Err(e) = app::with_env(|env| post_notification(env, &current)) {
                    log::error!("service: notification update: {e}");
                }
            }
        }
    }
}

/// Re-posts the foreground notification (same id) with `status`.
fn post_notification(env: &mut Env, status: &Status) -> Result<()> {
    let app = app::get().ok_or(jni::errors::Error::NullPtr("app not initialized"))?;
    let manager = notification_manager(env, app.context())?;
    let notification = notification(env, app.context(), status)?;
    env.call_method(
        &manager,
        jni_str!("notify"),
        jni_sig!("(ILandroid/app/Notification;)V"),
        &[JValue::Int(NOTIFICATION_ID), (&notification).into()],
    )?;
    Ok(())
}

fn notification_manager<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    let name = env.new_string("notification")?;
    env.call_method(
        context,
        jni_str!("getSystemService"),
        jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
        &[(&name).into()],
    )?
    .l()
}

fn create_channel(env: &mut Env, context: &JObject) -> Result<()> {
    let id = env.new_string(CHANNEL_ID)?;
    let name = env.new_string(CHANNEL_NAME)?;
    let channel = env.new_object(
        jni_str!("android/app/NotificationChannel"),
        jni_sig!("(Ljava/lang/String;Ljava/lang/CharSequence;I)V"),
        &[(&id).into(), (&name).into(), JValue::Int(IMPORTANCE_LOW)],
    )?;
    env.call_method(&channel, jni_str!("setShowBadge"), jni_sig!("(Z)V"), &[JValue::Bool(false)])?;
    let manager = notification_manager(env, context)?;
    env.call_method(
        &manager,
        jni_str!("createNotificationChannel"),
        jni_sig!("(Landroid/app/NotificationChannel;)V"),
        &[(&channel).into()],
    )?;
    Ok(())
}

fn notification<'local>(env: &mut Env<'local>, context: &JObject, status: &Status) -> Result<JObject<'local>> {
    // There is no resources.arsc yet, so the icon is a framework drawable.
    let icon = env
        .get_static_field(jni_str!("android/R$drawable"), jni_str!("stat_sys_data_bluetooth"), jni_sig!("I"))?
        .i()?;
    let channel = env.new_string(CHANNEL_ID)?;
    let text = env.new_string(status.text())?;
    let builder = env.new_object(
        jni_str!("android/app/Notification$Builder"),
        jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
        &[context.into(), (&channel).into()],
    )?;
    // Each setter returns the builder again: a new local ref per call, freed with the
    // caller's frame.
    let b = jni_sig!("(I)Landroid/app/Notification$Builder;");
    env.call_method(&builder, jni_str!("setSmallIcon"), &b, &[JValue::Int(icon)])?;
    env.call_method(
        &builder,
        jni_str!("setContentTitle"),
        jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/Notification$Builder;"),
        &[(&text).into()],
    )?;
    let z = jni_sig!("(Z)Landroid/app/Notification$Builder;");
    env.call_method(&builder, jni_str!("setOngoing"), &z, &[JValue::Bool(true)])?;
    env.call_method(&builder, jni_str!("setShowWhen"), &z, &[JValue::Bool(false)])?;
    env.call_method(&builder, jni_str!("setOnlyAlertOnce"), &z, &[JValue::Bool(true)])?;
    env.call_method(
        &builder,
        jni_str!("setForegroundServiceBehavior"),
        &b,
        &[JValue::Int(FOREGROUND_SERVICE_IMMEDIATE)],
    )?;
    // Not offered when the Mac doesn't share its clipboard (the tile then says so).
    if matches!(status, Status::Connected(_)) && core::session().is_none_or(|s| s.clipboard) {
        // Opens ClipActivity, which can read the clipboard (the service can't) and sends it.
        let title = env.new_string("Send clipboard")?;
        let intent = clipboard::send_intent(env, context)?;
        let action = env.new_object(
            jni_str!("android/app/Notification$Action$Builder"),
            jni_sig!("(Landroid/graphics/drawable/Icon;Ljava/lang/CharSequence;Landroid/app/PendingIntent;)V"),
            &[(&JObject::null()).into(), (&title).into(), (&intent).into()],
        )?;
        let action = env.call_method(&action, jni_str!("build"), jni_sig!("()Landroid/app/Notification$Action;"), &[])?.l()?;
        env.call_method(
            &builder,
            jni_str!("addAction"),
            jni_sig!("(Landroid/app/Notification$Action;)Landroid/app/Notification$Builder;"),
            &[(&action).into()],
        )?;
    }
    env.call_method(&builder, jni_str!("build"), jni_sig!("()Landroid/app/Notification;"), &[])?.l()
}
