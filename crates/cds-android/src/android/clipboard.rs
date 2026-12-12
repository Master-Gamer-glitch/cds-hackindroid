//! The system clipboard: puts clips from the Mac on it.
//!
//! A clip from the Mac carries its id in the ClipDescription extras, so it is recognized and
//! not sent back even after the process restarts; images from the Mac are served by
//! `ClipProvider` (see provider.rs) under [`AUTHORITY`].

use jni::errors::{Error, Result};
use jni::objects::{JObject, JObjectArray, JString};
use jni::{Env, JValue, jni_sig, jni_str};

use super::app;
use crate::clip;

/// The ContentProvider serving images from the Mac.
pub const AUTHORITY: &str = "org.hackindroid.cds.clip";
const LABEL: &str = "cds";
/// ClipDescription extra holding the Mac's clip id.
const EXTRA_CLIP_ID: &str = "org.hackindroid.cds.CLIP_ID";

/// The clip target the service hands to [`clip::receive`].
pub struct Clipboard;

impl clip::Target for Clipboard {
    fn set_text(&self, id: u64, text: &str) -> std::result::Result<(), String> {
        app::with_env(|env| set_text(env, id, text)).map_err(|e| e.to_string())
    }

    fn set_image(&self, id: u64, mime: &str, data: Vec<u8>) -> std::result::Result<(), String> {
        let app = app::get().ok_or("app not initialized")?;
        let name = clip::save_image(app.cache_dir(), id, mime, &data).map_err(|e| format!("saving the image: {e}"))?;
        drop(data);
        let uri = format!("content://{AUTHORITY}/{name}");
        app::with_env(|env| set_uri(env, id, mime, &uri)).map_err(|e| e.to_string())
    }
}

fn set_text(env: &mut Env, id: u64, text: &str) -> Result<()> {
    env.with_local_frame(8, |env| {
        let label = env.new_string(LABEL)?;
        let text = env.new_string(text)?;
        let clip = env
            .call_static_method(
                jni_str!("android/content/ClipData"),
                jni_str!("newPlainText"),
                jni_sig!("(Ljava/lang/CharSequence;Ljava/lang/CharSequence;)Landroid/content/ClipData;"),
                &[(&label).into(), (&text).into()],
            )?
            .l()?;
        set_primary(env, id, &clip)
    })
}

/// Puts a content URI on the clipboard. Built by hand rather than with ClipData.newUri, which
/// would ask the provider for the type the caller already knows.
fn set_uri(env: &mut Env, id: u64, mime: &str, uri: &str) -> Result<()> {
    env.with_local_frame(16, |env| {
        let label = env.new_string(LABEL)?;
        let mime = env.new_string(mime)?;
        let mimes = JObjectArray::<JString>::new(env, 1, &mime)?;
        let description = env.new_object(
            jni_str!("android/content/ClipDescription"),
            jni_sig!("(Ljava/lang/CharSequence;[Ljava/lang/String;)V"),
            &[(&label).into(), (&mimes).into()],
        )?;
        let uri = parse_uri(env, uri)?;
        let item =
            env.new_object(jni_str!("android/content/ClipData$Item"), jni_sig!("(Landroid/net/Uri;)V"), &[(&uri).into()])?;
        let clip = env.new_object(
            jni_str!("android/content/ClipData"),
            jni_sig!("(Landroid/content/ClipDescription;Landroid/content/ClipData$Item;)V"),
            &[(&description).into(), (&item).into()],
        )?;
        set_primary(env, id, &clip)
    })
}

fn set_primary(env: &mut Env, id: u64, clip: &JObject) -> Result<()> {
    let app = app::get().ok_or(Error::NullPtr("app not initialized"))?;
    let description =
        env.call_method(clip, jni_str!("getDescription"), jni_sig!("()Landroid/content/ClipDescription;"), &[])?.l()?;
    let extras = env.new_object(jni_str!("android/os/PersistableBundle"), jni_sig!("()V"), &[])?;
    let key = env.new_string(EXTRA_CLIP_ID)?;
    env.call_method(&extras, jni_str!("putLong"), jni_sig!("(Ljava/lang/String;J)V"), &[
        (&key).into(),
        JValue::Long(id as i64),
    ])?;
    env.call_method(&description, jni_str!("setExtras"), jni_sig!("(Landroid/os/PersistableBundle;)V"), &[
        (&extras).into(),
    ])?;
    let manager = clipboard_manager(env, app.context())?;
    env.call_method(&manager, jni_str!("setPrimaryClip"), jni_sig!("(Landroid/content/ClipData;)V"), &[
        clip.into(),
    ])?;
    Ok(())
}

fn clipboard_manager<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    let name = env.new_string("clipboard")?;
    let manager = env
        .call_method(context, jni_str!("getSystemService"), jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"), &[
            (&name).into(),
        ])?
        .l()?;
    if manager.is_null() {
        return Err(Error::NullPtr("no clipboard service"));
    }
    Ok(manager)
}

fn parse_uri<'local>(env: &mut Env<'local>, uri: &str) -> Result<JObject<'local>> {
    let uri = env.new_string(uri)?;
    env.call_static_method(jni_str!("android/net/Uri"), jni_str!("parse"), jni_sig!("(Ljava/lang/String;)Landroid/net/Uri;"), &[
        (&uri).into(),
    ])?
    .l()
}

/// `obj.toString()`, or `None` for null.
pub fn to_string(env: &mut Env, obj: &JObject) -> Result<Option<String>> {
    if obj.is_null() {
        return Ok(None);
    }
    env.with_local_frame(2, |env| {
        let s = env.call_method(obj, jni_str!("toString"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if s.is_null() {
            return Ok(None);
        }
        Ok(Some(env.cast_local::<JString>(s)?.try_to_string(env)?))
    })
}
