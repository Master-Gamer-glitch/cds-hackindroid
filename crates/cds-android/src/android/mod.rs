//! Everything that talks to Java. Natives are exported under the JNI names stubs.rs implies
//! (`Java_org_hackindroid_cds_<Class>_<method>`); the activity is the framework's
//! NativeActivity, entered through `ANativeActivity_onCreate`.

pub mod activity;
pub mod app;
pub mod clipboard;
pub mod jni_util;
pub mod logger;
pub mod net;
pub mod provider;
pub mod proxy;
pub mod receiver;
pub mod service;
pub mod tile;
pub mod ui;
pub mod wifi;
