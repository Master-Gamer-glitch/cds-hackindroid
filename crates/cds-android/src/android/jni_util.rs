//! Error handling shared by every JNI entry point.
//!
//! Rules: a native method never returns with a Java exception it caused still pending (it is
//! logged and cleared), and never unwinds into Java. `EnvUnowned::with_env` wraps each entry
//! point in `catch_unwind`; [`LogAndClear`] turns errors and caught panics into a log line and a
//! default return value. The release profile builds with `panic = "abort"`, where a panic
//! aborts the process before any of this runs: there, panics must simply not happen.

use std::any::Any;

use jni::Env;
use jni::errors::{Error, ErrorPolicy, Result};

/// Logs `err` with `context`; if a Java exception is pending, logs it (class, message, stack)
/// and clears it.
pub fn log_error(env: &Env, context: &str, err: Error) {
    if env.exception_check() {
        match env.exception_catch() {
            Err(caught) => log::error!("{context}: {caught}"),
            Ok(()) => log::error!("{context}: {err}"),
        }
    } else {
        log::error!("{context}: {err}");
    }
}

/// Runs `f` in its own local reference frame; on error logs and clears, and returns `None`.
/// For steps that may fail without failing the whole callback.
pub fn attempt<T>(env: &mut Env, context: &str, f: impl FnOnce(&mut Env) -> Result<T>) -> Option<T> {
    match env.with_local_frame(16, f) {
        Ok(v) => Some(v),
        Err(e) => {
            log_error(env, context, e);
            None
        }
    }
}

/// [`ErrorPolicy`] for native methods: log and clear, then return the default value
/// (null, 0, false). The capture is the method's name, for the log.
pub struct LogAndClear;

impl<T: Default> ErrorPolicy<T, Error> for LogAndClear {
    type Captures<'unowned_env_local: 'native_method, 'native_method> = &'static str;

    fn on_error<'unowned_env_local: 'native_method, 'native_method>(
        env: &mut Env<'unowned_env_local>,
        context: &mut &'static str,
        err: Error,
    ) -> Result<T> {
        log_error(env, context, err);
        Ok(T::default())
    }

    fn on_panic<'unowned_env_local: 'native_method, 'native_method>(
        env: &mut Env<'unowned_env_local>,
        context: &mut &'static str,
        payload: Box<dyn Any + Send + 'static>,
    ) -> Result<T> {
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic".into());
        // Dropping the payload could itself panic; leak it instead.
        std::mem::forget(payload);
        if env.exception_check() {
            env.exception_clear();
        }
        log::error!("{context}: panic: {msg}");
        Ok(T::default())
    }
}
