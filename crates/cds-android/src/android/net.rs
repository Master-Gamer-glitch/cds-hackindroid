//! `org.hackindroid.cds.NetworkCallback` (stubs.rs): default-network changes, so the link
//! retries the Mac as soon as a network comes up instead of waiting out its backoff.
//!
//! The service registers it when it starts and unregisters it when it stops. Android calls it
//! on its ConnectivityThread, right after registering too if a network is up.

use std::sync::Mutex;

use jni::errors::{Error, Result};
use jni::objects::JObject;
use jni::refs::Global;
use jni::{Env, EnvUnowned, jni_sig, jni_str};

use super::app;
use super::jni_util::LogAndClear;
use crate::core::{self, Event};

static CALLBACK: Mutex<Option<Global<JObject<'static>>>> = Mutex::new(None);

/// Registers the callback with `ConnectivityManager.registerDefaultNetworkCallback`, unless
/// it is registered already.
pub fn register(env: &mut Env) -> Result<()> {
    let app = app::get().ok_or(Error::NullPtr("app not initialized"))?;
    let mut slot = CALLBACK.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        return Ok(());
    }
    env.with_local_frame(8, |env| {
        let class = app::load_class(env, "org.hackindroid.cds.NetworkCallback")?;
        let callback = env.new_object(&class, jni_sig!("()V"), &[])?;
        let manager = connectivity(env, app.context())?;
        env.call_method(
            &manager,
            jni_str!("registerDefaultNetworkCallback"),
            jni_sig!("(Landroid/net/ConnectivityManager$NetworkCallback;)V"),
            &[(&callback).into()],
        )?;
        *slot = Some(env.new_global_ref(&callback)?);
        log::debug!("net: callback registered");
        Ok(())
    })
}

/// Unregisters the callback, if registered.
pub fn unregister(env: &mut Env) -> Result<()> {
    let app = app::get().ok_or(Error::NullPtr("app not initialized"))?;
    let Some(callback) = CALLBACK.lock().unwrap_or_else(|e| e.into_inner()).take() else { return Ok(()) };
    env.with_local_frame(4, |env| {
        let manager = connectivity(env, app.context())?;
        env.call_method(
            &manager,
            jni_str!("unregisterNetworkCallback"),
            jni_sig!("(Landroid/net/ConnectivityManager$NetworkCallback;)V"),
            &[callback.as_obj().into()],
        )?;
        log::debug!("net: callback unregistered");
        Ok(())
    })
}

fn connectivity<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    let name = env.new_string("connectivity")?;
    let manager = env
        .call_method(
            context,
            jni_str!("getSystemService"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
            &[(&name).into()],
        )?
        .l()?;
    if manager.is_null() {
        return Err(Error::NullPtr("no ConnectivityManager"));
    }
    Ok(manager)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_NetworkCallback_onAvailable<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _network: JObject<'caller>,
) {
    env.with_env(|_env| -> Result<()> {
        log::debug!("net: default network available");
        core::send_event(Event::NetworkAvailable);
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "NetworkCallback.onAvailable")
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_NetworkCallback_onLost<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _network: JObject<'caller>,
) {
    env.with_env(|_env| -> Result<()> {
        log::debug!("net: default network lost");
        core::send_event(Event::NetworkLost);
        Ok(())
    })
    .resolve_with::<LogAndClear, _>(|| "NetworkCallback.onLost")
}
