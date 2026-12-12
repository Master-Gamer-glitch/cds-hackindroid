//! A `log` backend writing to logcat with tag `cds` (instead of the android_logger crate).

use std::ffi::{CString, c_char, c_int};

use log::{Level, LevelFilter, Log, Metadata, Record};

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

// android/log.h priorities.
const DEBUG: c_int = 3;
const INFO: c_int = 4;
const WARN: c_int = 5;
const ERROR: c_int = 6;

struct Logcat;

static LOGGER: Logcat = Logcat;

const MAX_LEVEL: LevelFilter =
    if cfg!(debug_assertions) { LevelFilter::Debug } else { LevelFilter::Info };

/// Installs the logger. Safe to call from every entry point; only the first call does anything.
pub fn init() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(MAX_LEVEL);
    }
}

impl Log for Logcat {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= MAX_LEVEL
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let prio = match record.level() {
            Level::Error => ERROR,
            Level::Warn => WARN,
            Level::Info => INFO,
            Level::Debug | Level::Trace => DEBUG,
        };
        let text = record.args().to_string().replace('\0', "\\0");
        // Messages from dependencies (jni, tokio) say where they come from.
        let text = match record.module_path() {
            Some(m) if !m.starts_with("cds_android") => format!("[{m}] {text}"),
            _ => text,
        };
        let Ok(text) = CString::new(text) else { return };
        // SAFETY: both strings are NUL-terminated and outlive the call.
        unsafe { __android_log_write(prio, c"cds".as_ptr(), text.as_ptr()) };
    }

    fn flush(&self) {}
}
