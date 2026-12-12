//! Toasts, and running code on Android's main thread from the core thread.

use std::sync::Mutex;

use jni::errors::{Error, Result};
use jni::objects::JObject;
use jni::{Env, JValue, jni_sig, jni_str};

use super::jni_util::log_error;
use super::{app, proxy};

// android.widget.Toast.LENGTH_SHORT / LENGTH_LONG
const LENGTH_SHORT: i32 = 0;
const LENGTH_LONG: i32 = 1;

/// Shows a toast from any thread (posted to the main thread). Texts over 40 characters stay
/// up longer.
pub fn toast(text: &str) {
    let text = text.to_owned();
    if let Err(e) = app::with_env(|env| run_on_main(env, move |env| show(env, &text))) {
        log::error!("ui: toast: {e}");
    }
}

/// Shows a toast now. Main thread only: Toast needs the calling thread's Looper.
pub fn show(env: &mut Env, text: &str) -> Result<()> {
    let app = app::get().ok_or(Error::NullPtr("app not initialized"))?;
    let length = if text.chars().count() > 40 { LENGTH_LONG } else { LENGTH_SHORT };
    env.with_local_frame(4, |env| {
        let text = env.new_string(text)?;
        let toast = env
            .call_static_method(
                jni_str!("android/widget/Toast"),
                jni_str!("makeText"),
                jni_sig!("(Landroid/content/Context;Ljava/lang/CharSequence;I)Landroid/widget/Toast;"),
                &[app.context().into(), (&text).into(), JValue::Int(length)],
            )?
            .l()?;
        env.call_method(&toast, jni_str!("show"), jni_sig!("()V"), &[])?;
        Ok(())
    })
}

/// Runs `f` once on the main thread: a `Runnable` proxy posted to a `Handler` on the main
/// looper. The proxy releases itself when it runs.
pub fn run_on_main<F>(env: &mut Env, f: F) -> Result<()>
where
    F: for<'l> FnOnce(&mut Env<'l>) -> Result<()> + Send + 'static,
{
    env.with_local_frame(8, |env| {
        let f = Mutex::new(Some(f));
        // A boot class, so FindClass finds it from the core thread too.
        let runnable = env.find_class(jni_str!("java/lang/Runnable"))?;
        let task = proxy::proxy(env, &runnable, move |env, call| {
            proxy::release(env, call.proxy)?;
            let f = f.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(f) = f {
                f(env)?;
            }
            Ok(JObject::null())
        })?;
        match post(env, &task) {
            Ok(true) => Ok(()),
            posted => {
                if let Err(e) = posted {
                    // Logs and clears the Java exception, so the release below can run.
                    log_error(env, "ui: posting to the main thread", e);
                }
                proxy::release(env, &task)?;
                Err(Error::NullPtr("can't post to the main thread"))
            }
        }
    })
}

fn post(env: &mut Env, task: &JObject) -> Result<bool> {
    let looper = env
        .call_static_method(jni_str!("android/os/Looper"), jni_str!("getMainLooper"), jni_sig!("()Landroid/os/Looper;"), &[])?
        .l()?;
    let handler = env.new_object(jni_str!("android/os/Handler"), jni_sig!("(Landroid/os/Looper;)V"), &[(&looper).into()])?;
    env.call_method(&handler, jni_str!("post"), jni_sig!("(Ljava/lang/Runnable;)Z"), &[task.into()])?.z()
}
