//! `org.hackindroid.cds.CdsService`: the foreground service that keeps the core running with
//! the app closed. Its notification shows the link state.

use jni::errors::Result;
use jni::objects::JObject;
use jni::sys::jint;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use super::app;
use super::jni_util::{LogAndClear, attempt, log_error};
use crate::core::{self, Status, Stop};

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
            // Until the link exists, all we can tell is whether a Mac was ever paired.
            let paired = app::files_dir().is_some_and(core::is_paired);
            core::set_status(if paired { Status::Waiting } else { Status::NotPaired });
        }
        let _ = attempt(env, "CdsService: notification channel", |env| create_channel(env, &this));
        // Android kills the app if startForeground doesn't follow startForegroundService
        // within seconds, so do it right here on the main thread.
        let started = env.with_local_frame(8, |env| {
            let notification = notification(env, &this, &core::status())?;
            env.call_method(
                &this,
                jni_str!("startForeground"),
                jni_sig!("(ILandroid/app/Notification;I)V"),
                &[
                    JValue::Int(NOTIFICATION_ID),
                    (&notification).into(),
                    JValue::Int(FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE),
                ],
            )?;
            Ok(())
        });
        if let Err(e) = started {
            // ForegroundServiceStartNotAllowedException or SecurityException: run nothing.
            log_error(env, "CdsService: startForeground", e);
            env.call_method(&this, jni_str!("stopSelf"), jni_sig!("()V"), &[])?;
            return Ok(());
        }
        core::start_work(run);
        log::info!("service: created");
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "CdsService.onCreate")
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
    env.with_env(|_env| -> Result<()> {
        core::stop_work();
        log::info!("service: destroyed");
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "CdsService.onDestroy")
}

/// The service's work on the core thread. For now it keeps the notification in step with the
/// status; the link to the Mac (cds-proto) will run here too.
async fn run(mut stop: Stop) {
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
    env.call_method(&builder, jni_str!("build"), jni_sig!("()Landroid/app/Notification;"), &[])?.l()
}
