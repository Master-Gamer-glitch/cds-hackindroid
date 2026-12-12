//! Process-wide Java state: the JavaVM, the Application context and its class loader.
//!
//! Set once by [`init`], from whichever component runs first, on Android's main thread. Other
//! threads get a JNI env through [`with_env`]; a `JNIEnv` is never kept or sent across threads.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use jni::errors::Result;
use jni::objects::{JClass, JClassLoader, JObject, JString, LoaderContext};
use jni::refs::Global;
use jni::sys::{JNI_VERSION_1_6, jint};
use jni::vm::JavaVM;
use jni::{Env, jni_sig, jni_str};

use super::jni_util::attempt;
use super::logger;
use crate::{core, store};

pub struct App {
    context: Global<JObject<'static>>,
    loader: Global<JClassLoader<'static>>,
    native_handler: Global<JClass<'static>>,
    files_dir: PathBuf,
    cache_dir: PathBuf,
    device_name: String,
}

static APP: OnceLock<App> = OnceLock::new();

/// Called when the library is loaded through `System.loadLibrary` (the stub classes' static
/// initializers). NativeActivity dlopens the library itself and doesn't call this, so the
/// activity path sets the VM up in `ANativeActivity_onCreate` instead.
///
/// # Safety
/// Called by the VM with its own valid `JavaVM` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn JNI_OnLoad(vm: *mut jni::sys::JavaVM, _reserved: *mut c_void) -> jint {
    let _ = std::panic::catch_unwind(|| {
        logger::init();
        if !vm.is_null() {
            // SAFETY: the VM hands us its own valid pointer.
            unsafe { JavaVM::from_raw(vm) };
        }
    });
    JNI_VERSION_1_6
}

/// Sets up the process state from any Context (activity, service or the receiver's context)
/// and starts the core. Cheap after the first call.
pub fn init(env: &mut Env, context: &JObject) -> Result<&'static App> {
    logger::init();
    if let Some(app) = APP.get() {
        return Ok(app);
    }
    let app = env.with_local_frame(16, |env| -> Result<App> {
        let ctx = env
            .call_method(context, jni_str!("getApplicationContext"), jni_sig!("()Landroid/content/Context;"), &[])?
            .l()?;
        let ctx = if ctx.is_null() { env.new_local_ref(context)? } else { ctx };
        let loader = env
            .call_method(&ctx, jni_str!("getClassLoader"), jni_sig!("()Ljava/lang/ClassLoader;"), &[])?
            .l()?;
        let loader = env.cast_local::<JClassLoader>(loader)?;
        // Cached now, on the main thread: app classes can't be found by name from threads the
        // JVM didn't start. Not initialized here, so this never re-enters JNI_OnLoad.
        let native_handler = LoaderContext::Loader(&loader).load_class(
            env,
            jni_str!("org.hackindroid.cds.NativeHandler"),
            false,
        )?;
        let files_dir = dir_path(env, &ctx, jni_str!("getFilesDir"))?;
        let cache_dir = dir_path(env, &ctx, jni_str!("getCacheDir"))?;
        let device_name = attempt(env, "app: device name", |env| device_name(env, &ctx))
            .and_then(|n| store::clean_name(&n))
            .unwrap_or_else(|| "Android".into());
        Ok(App {
            context: env.new_global_ref(&ctx)?,
            loader: env.new_global_ref(&loader)?,
            native_handler: env.new_global_ref(&native_handler)?,
            files_dir: files_dir.into(),
            cache_dir: cache_dir.into(),
            device_name,
        })
    })?;
    // All callers are on the main thread, so there is no race; if there were, the loser's
    // global refs would just be deleted here.
    let app = APP.get_or_init(move || app);
    core::start();
    // Until the link runs, the status says who is paired (the clipboard's messages name the Mac).
    if core::status() == core::Status::NotPaired
        && let Some(mac) = store::load_mac(app.files_dir())
    {
        core::set_status(core::Status::Waiting(mac.name));
    }
    log::info!("app: initialized");
    Ok(app)
}

/// The process state, once [`init`] has run.
pub fn get() -> Option<&'static App> {
    APP.get()
}

impl App {
    /// The Application context: safe to keep, unlike an Activity or Service.
    pub fn context(&self) -> &JObject<'static> {
        self.context.as_obj()
    }

    /// `org.hackindroid.cds.NativeHandler`.
    pub fn native_handler_class(&self) -> &JClass<'static> {
        &self.native_handler
    }

    pub fn class_loader(&self) -> &JClassLoader<'static> {
        &self.loader
    }

    /// The app's private files dir, for keys and pairing state.
    pub fn files_dir(&self) -> &Path {
        &self.files_dir
    }

    /// The app's cache dir, for received clipboard images.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// The name the user gave the device (Settings, About), else its model, as of start.
    pub fn device_name(&self) -> &str {
        &self.device_name
    }
}

/// The absolute path of the dir a `()Ljava/io/File;` Context method returns, e.g. getCacheDir.
pub fn dir_path(env: &mut Env, context: &JObject, method: &jni::strings::JNIStr) -> Result<String> {
    env.with_local_frame(4, |env| {
        let dir = env.call_method(context, method, jni_sig!("()Ljava/io/File;"), &[])?.l()?;
        if dir.is_null() {
            return Err(jni::errors::Error::NullPtr("no such dir"));
        }
        let path = env
            .call_method(&dir, jni_str!("getAbsolutePath"), jni_sig!("()Ljava/lang/String;"), &[])?
            .l()?;
        env.cast_local::<JString>(path)?.try_to_string(env)
    })
}

/// `Settings.Global` `device_name`, else `Build.MODEL`.
fn device_name(env: &mut Env, context: &JObject) -> Result<String> {
    let resolver = env
        .call_method(context, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?
        .l()?;
    let key = env.new_string("device_name")?;
    let name = env
        .call_static_method(
            jni_str!("android/provider/Settings$Global"),
            jni_str!("getString"),
            jni_sig!("(Landroid/content/ContentResolver;Ljava/lang/String;)Ljava/lang/String;"),
            &[(&resolver).into(), (&key).into()],
        )?
        .l()?;
    if !name.is_null() {
        let name = env.cast_local::<JString>(name)?.try_to_string(env)?;
        if !name.trim().is_empty() {
            return Ok(name);
        }
    }
    let model = env.get_static_field(jni_str!("android/os/Build"), jni_str!("MODEL"), jni_sig!("Ljava/lang/String;"))?.l()?;
    if model.is_null() {
        return Ok(String::new());
    }
    env.cast_local::<JString>(model)?.try_to_string(env)
}

/// The app's private files dir, once [`init`] has run.
pub fn files_dir() -> Option<&'static Path> {
    get().map(App::files_dir)
}

/// Runs `f` with a JNI env on the current thread, attaching it (permanently) if needed. Each
/// call gets its own local reference frame, and a Java exception thrown inside comes back as
/// `Error::CaughtJavaException`, already cleared.
pub fn with_env<T>(f: impl FnOnce(&mut Env) -> Result<T>) -> Result<T> {
    JavaVM::singleton()?.attach_current_thread(f)
}

/// Loads an app class (dotted name) through the app's class loader, from any thread.
pub fn load_class<'local>(env: &mut Env<'local>, name: &str) -> Result<JClass<'local>> {
    let app = get().ok_or(jni::errors::Error::NullPtr("app not initialized"))?;
    let name = jni::strings::JNIString::new(name);
    LoaderContext::Loader(app.class_loader()).load_class(env, name, true)
}

/// Starts `CdsService` as a foreground service.
pub fn start_service(env: &mut Env) -> Result<()> {
    let app = get().ok_or(jni::errors::Error::NullPtr("app not initialized"))?;
    env.with_local_frame(8, |env| {
        let intent = env.new_object(jni_str!("android/content/Intent"), jni_sig!("()V"), &[])?;
        let name = env.new_string("org.hackindroid.cds.CdsService")?;
        env.call_method(
            &intent,
            jni_str!("setClassName"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Landroid/content/Intent;"),
            &[app.context().into(), (&name).into()],
        )?;
        env.call_method(
            app.context(),
            jni_str!("startForegroundService"),
            jni_sig!("(Landroid/content/Intent;)Landroid/content/ComponentName;"),
            &[(&intent).into()],
        )?;
        log::info!("app: service start requested");
        Ok(())
    })
}
