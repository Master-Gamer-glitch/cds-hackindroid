//! Wi-Fi multicast lock. Many Wi-Fi drivers drop multicast packets while the screen is off
//! unless an app holds one, which mDNS browsing for the Mac needs.

use jni::errors::Result;
use jni::objects::JObject;
use jni::refs::Global;
use jni::{Env, JValue, jni_sig, jni_str};

use super::app;

/// A held `WifiManager.MulticastLock`; released on drop (or with [`MulticastLock::release`]).
pub struct MulticastLock {
    lock: Global<JObject<'static>>,
}

impl MulticastLock {
    /// Creates and acquires a non-reference-counted lock with `tag` (shown in `dumpsys wifi`).
    pub fn acquire(env: &mut Env, tag: &str) -> Result<MulticastLock> {
        let app = app::get().ok_or(jni::errors::Error::NullPtr("app not initialized"))?;
        env.with_local_frame(8, |env| {
            let name = env.new_string("wifi")?;
            // From the Application context: a WifiManager from another context can leak it.
            let wifi = env
                .call_method(
                    app.context(),
                    jni_str!("getSystemService"),
                    jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
                    &[(&name).into()],
                )?
                .l()?;
            if wifi.is_null() {
                return Err(jni::errors::Error::NullPtr("no WifiManager"));
            }
            let tag = env.new_string(tag)?;
            let lock = env
                .call_method(
                    &wifi,
                    jni_str!("createMulticastLock"),
                    jni_sig!("(Ljava/lang/String;)Landroid/net/wifi/WifiManager$MulticastLock;"),
                    &[(&tag).into()],
                )?
                .l()?;
            env.call_method(&lock, jni_str!("setReferenceCounted"), jni_sig!("(Z)V"), &[JValue::Bool(false)])?;
            env.call_method(&lock, jni_str!("acquire"), jni_sig!("()V"), &[])?;
            log::debug!("wifi: multicast lock acquired");
            Ok(MulticastLock { lock: env.new_global_ref(&lock)? })
        })
    }

    /// Releases the lock now (dropping it does the same).
    pub fn release(self) {}

    fn release_with(&self, env: &mut Env) -> Result<()> {
        env.call_method(self.lock.as_obj(), jni_str!("release"), jni_sig!("()V"), &[])?;
        log::debug!("wifi: multicast lock released");
        Ok(())
    }
}

impl Drop for MulticastLock {
    fn drop(&mut self) {
        // Attaches this thread if it isn't (the core thread stays attached once it is).
        if let Err(e) = app::with_env(|env| self.release_with(env)) {
            log::error!("wifi: releasing the multicast lock: {e}");
        }
    }
}
