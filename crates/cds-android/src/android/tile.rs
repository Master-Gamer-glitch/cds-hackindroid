//! `org.hackindroid.cds.ClipTile`: the "Send clipboard" Quick Settings tile.
//!
//! A tile can't read the clipboard (only the app with window focus can), so a tap opens
//! `ClipActivity`, which reads it once it has focus, sends it, and finishes. The tile shows
//! whether the Mac is connected.

use jni::errors::Result;
use jni::objects::JObject;
use jni::sys::jint;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use super::jni_util::LogAndClear;
use super::{app, clipboard};
use crate::core::{self, Status};

// android.service.quicksettings.Tile states
const STATE_INACTIVE: jint = 1;
const STATE_ACTIVE: jint = 2;
// Android 14: startActivityAndCollapse(Intent) throws; it takes a PendingIntent instead.
const UPSIDE_DOWN_CAKE: jint = 34;

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipTile_onStartListening<'caller>(
    mut env: EnvUnowned<'caller>,
    this: JObject<'caller>,
) {
    env.with_env(|env| -> Result<()> {
        app::init(env, &this)?;
        update(env, &this)
    })
    .resolve_with::<LogAndClear, _>(|| "ClipTile.onStartListening")
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipTile_onClick<'caller>(
    mut env: EnvUnowned<'caller>,
    this: JObject<'caller>,
) {
    env.with_env(|env| -> Result<()> {
        app::init(env, &this)?;
        log::info!("tile: send clipboard");
        if sdk_int(env)? >= UPSIDE_DOWN_CAKE {
            let pending = clipboard::send_intent(env, &this)?;
            env.call_method(&this, jni_str!("startActivityAndCollapse"), jni_sig!("(Landroid/app/PendingIntent;)V"), &[
                (&pending).into(),
            ])?;
        } else {
            let intent = clipboard::clip_intent(env, &this)?;
            env.call_method(&this, jni_str!("startActivityAndCollapse"), jni_sig!("(Landroid/content/Intent;)V"), &[
                (&intent).into(),
            ])?;
        }
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "ClipTile.onClick")
}

/// Shows the tile active with the Mac's name while connected.
fn update(env: &mut Env, this: &JObject) -> Result<()> {
    let tile = env.call_method(this, jni_str!("getQsTile"), jni_sig!("()Landroid/service/quicksettings/Tile;"), &[])?.l()?;
    if tile.is_null() {
        return Ok(());
    }
    let (state, subtitle) = match core::status() {
        Status::Connected(mac) => (STATE_ACTIVE, mac),
        _ => (STATE_INACTIVE, "Not connected".to_string()),
    };
    let subtitle = env.new_string(subtitle)?;
    env.call_method(&tile, jni_str!("setState"), jni_sig!("(I)V"), &[JValue::Int(state)])?;
    env.call_method(&tile, jni_str!("setSubtitle"), jni_sig!("(Ljava/lang/CharSequence;)V"), &[(&subtitle).into()])?;
    env.call_method(&tile, jni_str!("updateTile"), jni_sig!("()V"), &[])?;
    Ok(())
}

fn sdk_int(env: &mut Env) -> Result<jint> {
    env.get_static_field(jni_str!("android/os/Build$VERSION"), jni_str!("SDK_INT"), jni_sig!("I"))?.i()
}
