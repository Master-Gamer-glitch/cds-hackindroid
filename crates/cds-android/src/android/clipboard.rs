//! The system clipboard: puts clips from the Mac on it, and reads it (or a share) for the Mac.
//!
//! A clip from the Mac carries its id in the ClipDescription extras, so it is recognized and
//! not sent back even after the process restarts; images from the Mac are served by
//! `ClipProvider` (see provider.rs) under [`AUTHORITY`].
//!
//! Android 10+ lets only the app with window focus (or the default keyboard) read the
//! clipboard, so [`read`] is called by the activity once it has focus. Writing works from the
//! background service.

use std::fs::File;
use std::io::Read as _;
use std::os::fd::{FromRawFd, OwnedFd};

use cds_proto::{ClipContent, MAX_CLIP_IMAGE};
use jni::errors::{Error, Result};
use jni::objects::{JObject, JObjectArray, JString};
use jni::{Env, JValue, jni_sig, jni_str};

use super::{app, ui};
use crate::clip::{self, Outcome};

/// The ContentProvider serving images from the Mac.
pub const AUTHORITY: &str = "org.hackindroid.cds.clip";
/// The activity the tile and the notification action open to read the clipboard.
const CLIP_ACTIVITY: &str = "org.hackindroid.cds.ClipActivity";
const LABEL: &str = "cds";
/// ClipDescription extra holding the Mac's clip id.
const EXTRA_CLIP_ID: &str = "org.hackindroid.cds.CLIP_ID";
// android.content.ClipDescription.EXTRA_IS_SENSITIVE
const EXTRA_IS_SENSITIVE: &str = "android.content.extra.IS_SENSITIVE";
const ACTION_SEND: &str = "android.intent.action.SEND";
const EXTRA_TEXT: &str = "android.intent.extra.TEXT";
const EXTRA_STREAM: &str = "android.intent.extra.STREAM";
// android.content.Intent flags
const FLAG_ACTIVITY_NEW_TASK: i32 = 0x1000_0000;
const FLAG_ACTIVITY_NO_ANIMATION: i32 = 0x0001_0000;
// android.app.PendingIntent flags
const FLAG_IMMUTABLE: i32 = 0x0400_0000;
const FLAG_UPDATE_CURRENT: i32 = 0x0800_0000;

/// What was found to send.
pub enum Read {
    Text(String),
    /// An image, still to be read from `fd` (off the main thread).
    Image { mime: String, fd: OwnedFd },
    /// Nothing to send, and why.
    Skip(Outcome),
}

// bionic's mallopt: M_PURGE returns the allocator's cached free memory to the system.
const M_PURGE: std::ffi::c_int = -101;

unsafe extern "C" {
    fn mallopt(param: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
}

/// For [`clip::set_release`]: a clip image is a few MB the allocator would otherwise keep.
pub fn purge() {
    // SAFETY: a plain libc call; M_PURGE takes no pointer.
    unsafe { mallopt(M_PURGE, 0) };
}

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

/// Reads the clipboard's first item. `context` must be the activity with window focus.
/// Clips from the Mac and clips marked sensitive are recognized from the description alone,
/// without reading the clip (which Android reports to the user).
pub fn read(env: &mut Env, context: &JObject) -> Result<Read> {
    env.with_local_frame(16, |env| {
        let manager = clipboard_manager(env, context)?;
        let description = env
            .call_method(&manager, jni_str!("getPrimaryClipDescription"), jni_sig!("()Landroid/content/ClipDescription;"), &[])?
            .l()?;
        if description.is_null() {
            return Ok(Read::Skip(Outcome::Empty));
        }
        let extras =
            env.call_method(&description, jni_str!("getExtras"), jni_sig!("()Landroid/os/PersistableBundle;"), &[])?.l()?;
        if !extras.is_null() {
            let key = env.new_string(EXTRA_IS_SENSITIVE)?;
            let sensitive = env
                .call_method(&extras, jni_str!("getBoolean"), jni_sig!("(Ljava/lang/String;Z)Z"), &[
                    (&key).into(),
                    JValue::Bool(false),
                ])?
                .z()?;
            if sensitive {
                return Ok(Read::Skip(Outcome::Sensitive));
            }
            let key = env.new_string(EXTRA_CLIP_ID)?;
            if env.call_method(&extras, jni_str!("containsKey"), jni_sig!("(Ljava/lang/String;)Z"), &[(&key).into()])?.z()? {
                return Ok(Read::Skip(clip::already()));
            }
        }
        let clip = env.call_method(&manager, jni_str!("getPrimaryClip"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
        if clip.is_null() || env.call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?.i()? < 1 {
            return Ok(Read::Skip(Outcome::Empty));
        }
        let item = env
            .call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[JValue::Int(0)])?
            .l()?;
        let text = env.call_method(&item, jni_str!("getText"), jni_sig!("()Ljava/lang/CharSequence;"), &[])?.l()?;
        if let Some(text) = to_string(env, &text)? {
            return Ok(Read::Text(text));
        }
        let uri = env.call_method(&item, jni_str!("getUri"), jni_sig!("()Landroid/net/Uri;"), &[])?.l()?;
        if uri.is_null() {
            return Ok(Read::Skip(Outcome::Unsupported)); // an Intent
        }
        let scheme = env.call_method(&uri, jni_str!("getScheme"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if to_string(env, &scheme)?.as_deref() != Some("content") {
            // A link copied as a URI.
            return Ok(to_string(env, &uri)?.map_or(Read::Skip(Outcome::Empty), Read::Text));
        }
        let authority = env.call_method(&uri, jni_str!("getAuthority"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if to_string(env, &authority)?.as_deref() == Some(AUTHORITY) {
            return Ok(Read::Skip(clip::already()));
        }
        let mime = match content_type(env, context, &uri)? {
            Some(m) => Some(m),
            None => {
                let m = env
                    .call_method(&description, jni_str!("getMimeType"), jni_sig!("(I)Ljava/lang/String;"), &[JValue::Int(0)])?
                    .l()?;
                to_string(env, &m)?
            }
        };
        image(env, context, &uri, mime)
    })
}

/// The clipboard's text, wherever it came from (for pairing links copied on the Mac, which
/// [`read`] skips as the Mac's).
pub fn text(env: &mut Env, context: &JObject) -> Result<Option<String>> {
    env.with_local_frame(8, |env| {
        let manager = clipboard_manager(env, context)?;
        let clip = env.call_method(&manager, jni_str!("getPrimaryClip"), jni_sig!("()Landroid/content/ClipData;"), &[])?.l()?;
        if clip.is_null() || env.call_method(&clip, jni_str!("getItemCount"), jni_sig!("()I"), &[])?.i()? < 1 {
            return Ok(None);
        }
        let item = env
            .call_method(&clip, jni_str!("getItemAt"), jni_sig!("(I)Landroid/content/ClipData$Item;"), &[JValue::Int(0)])?
            .l()?;
        let text = env.call_method(&item, jni_str!("getText"), jni_sig!("()Ljava/lang/CharSequence;"), &[])?.l()?;
        to_string(env, &text)
    })
}

/// Reads what an `ACTION_SEND` share carries: text, or an image.
pub fn read_share(env: &mut Env, context: &JObject, intent: &JObject) -> Result<Read> {
    env.with_local_frame(16, |env| {
        let action = env.call_method(intent, jni_str!("getAction"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if to_string(env, &action)?.as_deref() != Some(ACTION_SEND) {
            return Ok(Read::Skip(Outcome::Unsupported));
        }
        let ty = env.call_method(intent, jni_str!("getType"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        let ty = to_string(env, &ty)?.unwrap_or_default();
        if ty.starts_with("image/") {
            let key = env.new_string(EXTRA_STREAM)?;
            let uri = env
                .call_method(intent, jni_str!("getParcelableExtra"), jni_sig!("(Ljava/lang/String;)Landroid/os/Parcelable;"), &[
                    (&key).into(),
                ])?
                .l()?;
            if uri.is_null() || !env.is_instance_of(&uri, jni_str!("android/net/Uri"))? {
                return Ok(Read::Skip(Outcome::Empty));
            }
            let mime = content_type(env, context, &uri)?.or(Some(ty));
            return image(env, context, &uri, mime);
        }
        let key = env.new_string(EXTRA_TEXT)?;
        let text = env
            .call_method(intent, jni_str!("getCharSequenceExtra"), jni_sig!("(Ljava/lang/String;)Ljava/lang/CharSequence;"), &[
                (&key).into(),
            ])?
            .l()?;
        Ok(to_string(env, &text)?.map_or(Read::Skip(Outcome::Unsupported), Read::Text))
    })
}

/// Opens an image URI for reading; anything that isn't an image is skipped.
fn image(env: &mut Env, context: &JObject, uri: &JObject, mime: Option<String>) -> Result<Read> {
    let Some(mime) = mime.filter(|m| m.starts_with("image/")) else {
        return Ok(Read::Skip(Outcome::Unsupported));
    };
    let resolver = resolver(env, context)?;
    let mode = env.new_string("r")?;
    let pfd = env
        .call_method(
            &resolver,
            jni_str!("openFileDescriptor"),
            jni_sig!("(Landroid/net/Uri;Ljava/lang/String;)Landroid/os/ParcelFileDescriptor;"),
            &[uri.into(), (&mode).into()],
        )?
        .l()?;
    if pfd.is_null() {
        return Ok(Read::Skip(Outcome::Failed));
    }
    let fd = env.call_method(&pfd, jni_str!("detachFd"), jni_sig!("()I"), &[])?.i()?;
    // SAFETY: detachFd hands the descriptor over; nothing else closes it now.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    Ok(Read::Image { mime, fd })
}

/// Sends what [`read`] or [`read_share`] found (see [`clip::send_soon`]). `done` gets the
/// outcome, on this thread or the core thread. An image is read first on a short-lived thread
/// (it may be large, or slow to come).
pub fn submit(read: Read, done: impl FnOnce(Outcome) + Send + 'static) {
    let done = move |outcome: Outcome| {
        log::info!("clipboard: {outcome:?}");
        done(outcome);
    };
    match read {
        Read::Skip(outcome) => done(outcome),
        Read::Text(text) => clip::send_soon(ClipContent::Text(text), done),
        Read::Image { mime, fd } => {
            let spawned = std::thread::Builder::new()
                .name("cds-clip-read".into())
                .spawn(move || match read_image(mime, fd) {
                    Ok(content) => clip::send_soon(content, done),
                    Err(outcome) => done(outcome),
                });
            if let Err(e) = spawned {
                log::error!("clipboard: can't start a thread to read the image: {e}");
            }
        }
    }
}

fn read_image(mime: String, fd: OwnedFd) -> std::result::Result<ClipContent, Outcome> {
    let mut file = File::from(fd);
    let mut data = Vec::new();
    if let Ok(meta) = file.metadata()
        && meta.is_file()
    {
        if meta.len() > MAX_CLIP_IMAGE as u64 {
            return Err(Outcome::TooBig);
        }
        data.reserve_exact(meta.len() as usize);
    }
    if let Err(e) = (&mut file).take(MAX_CLIP_IMAGE as u64 + 1).read_to_end(&mut data) {
        log::warn!("clipboard: reading the image: {e}");
        return Err(Outcome::Failed);
    }
    if data.len() > MAX_CLIP_IMAGE {
        return Err(Outcome::TooBig);
    }
    // Shares may say only image/*; the bytes say what it is.
    let mime = clip::sniff_image(&data).map_or(mime, String::from);
    Ok(ClipContent::Image { mime, data })
}

/// Shows the outcome as a toast (from any thread).
pub fn tell(outcome: &Outcome) {
    ui::toast(&outcome.text());
}

/// Empties the clipboard.
pub fn clear(env: &mut Env, context: &JObject) -> Result<()> {
    env.with_local_frame(4, |env| {
        let manager = clipboard_manager(env, context)?;
        env.call_method(&manager, jni_str!("clearPrimaryClip"), jni_sig!("()V"), &[])?;
        Ok(())
    })
}

/// An Intent opening `ClipActivity`, which reads the clipboard once it has focus, sends it,
/// and finishes.
pub fn clip_intent<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    env.with_local_frame_returning_local::<_, JObject, _>(4, |env| {
        let intent = env.new_object(jni_str!("android/content/Intent"), jni_sig!("()V"), &[])?;
        let name = env.new_string(CLIP_ACTIVITY)?;
        env.call_method(
            &intent,
            jni_str!("setClassName"),
            jni_sig!("(Landroid/content/Context;Ljava/lang/String;)Landroid/content/Intent;"),
            &[context.into(), (&name).into()],
        )?;
        env.call_method(&intent, jni_str!("addFlags"), jni_sig!("(I)Landroid/content/Intent;"), &[JValue::Int(
            FLAG_ACTIVITY_NEW_TASK | FLAG_ACTIVITY_NO_ANIMATION,
        )])?;
        Ok(intent)
    })
}

/// [`clip_intent`] as a PendingIntent, for the tile (Android 14+) and the notification action.
pub fn send_intent<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    env.with_local_frame_returning_local::<_, JObject, _>(4, |env| {
        let intent = clip_intent(env, context)?;
        env.call_static_method(
            jni_str!("android/app/PendingIntent"),
            jni_str!("getActivity"),
            jni_sig!("(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;"),
            &[context.into(), JValue::Int(0), (&intent).into(), JValue::Int(FLAG_IMMUTABLE | FLAG_UPDATE_CURRENT)],
        )?
        .l()
    })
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

fn resolver<'local>(env: &mut Env<'local>, context: &JObject) -> Result<JObject<'local>> {
    env.call_method(context, jni_str!("getContentResolver"), jni_sig!("()Landroid/content/ContentResolver;"), &[])?.l()
}

/// The type a content URI's provider gives, if any.
fn content_type(env: &mut Env, context: &JObject, uri: &JObject) -> Result<Option<String>> {
    let resolver = resolver(env, context)?;
    let ty = env
        .call_method(&resolver, jni_str!("getType"), jni_sig!("(Landroid/net/Uri;)Ljava/lang/String;"), &[uri.into()])?
        .l()?;
    to_string(env, &ty)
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
