//! The cds Android app. See stubs.rs for the Java classes dexgen generates.
//!
//! The modules at the top are plain Rust and build and test on the host. Everything that
//! talks to Java lives in `android` and only builds for Android.

#[cfg(target_os = "android")]
pub mod android;
pub mod clip;
pub mod core;
pub mod launch;
pub mod link;
pub mod registry;
pub mod store;
