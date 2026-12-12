//! `org.hackindroid.cds.BootReceiver`: starts the service after a reboot or an app update, if a
//! Mac is paired. Both broadcasts are exempt from the background foreground-service start
//! limits, and connectedDevice isn't among the types Android 15 bars from BOOT_COMPLETED.

use jni::errors::Result;
use jni::objects::{JObject, JString};
use jni::{EnvUnowned, jni_sig, jni_str};

use super::app;
use super::jni_util::LogAndClear;
use crate::core;

const ACTIONS: [&str; 2] =
    ["android.intent.action.BOOT_COMPLETED", "android.intent.action.MY_PACKAGE_REPLACED"];

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_BootReceiver_onReceive<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    context: JObject<'caller>,
    intent: JObject<'caller>,
) {
    env.with_env(|env| -> Result<()> {
        let app = app::init(env, &context)?;
        let action = if intent.is_null() {
            String::new()
        } else {
            let action =
                env.call_method(&intent, jni_str!("getAction"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
            env.cast_local::<JString>(action)?.try_to_string(env).unwrap_or_default()
        };
        if !ACTIONS.contains(&action.as_str()) {
            log::warn!("receiver: ignoring {action:?}");
            return Ok(());
        }
        if !core::is_paired(app.files_dir()) {
            log::info!("receiver: {action}, not paired, not starting");
            return Ok(());
        }
        log::info!("receiver: {action}, starting the service");
        app::start_service(env)
    })
    .resolve_with::<LogAndClear, _>(|| "BootReceiver.onReceive")
}
