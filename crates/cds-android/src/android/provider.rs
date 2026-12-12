//! `org.hackindroid.cds.ClipProvider`: serves the image from the Mac that is on the clipboard,
//! as `content://org.hackindroid.cds.clip/<id>.<ext>`, read-only.
//!
//! The provider isn't exported; the clipboard service grants the app that pastes read access
//! to the URI (the manifest sets grantUriPermissions). It only ever serves the files
//! `clip::save_image` wrote in the cache dir; other names are not found. It doesn't need the
//! rest of the app: Android creates it when the process starts, before anything else runs.

use jni::errors::Result;
use jni::objects::{JObject, JObjectArray, JString};
use jni::sys::{jboolean, jint};
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use super::app;
use super::clipboard::to_string;
use super::jni_util::LogAndClear;
use crate::clip;

// android.os.ParcelFileDescriptor.MODE_READ_ONLY
const MODE_READ_ONLY: jint = 0x1000_0000;
// android.provider.OpenableColumns
const DISPLAY_NAME: &str = "_display_name";
const SIZE: &str = "_size";

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_onCreate<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
) -> jboolean {
    true
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_getType<'caller>(
    mut env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    uri: JObject<'caller>,
) -> JString<'caller> {
    env.with_env(|env| -> Result<JString<'caller>> {
        match name(env, &uri)?.as_deref().and_then(clip::image_mime) {
            Some(mime) => env.new_string(mime),
            None => Ok(JString::null()),
        }
    })
    .resolve_with::<LogAndClear, _>(|| "ClipProvider.getType")
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_openFile<'caller>(
    mut env: EnvUnowned<'caller>,
    this: JObject<'caller>,
    uri: JObject<'caller>,
    mode: JString<'caller>,
) -> JObject<'caller> {
    env.with_env(|env| -> Result<JObject<'caller>> {
        let mode = to_string(env, &mode)?.unwrap_or_default();
        if mode != "r" {
            env.throw_new(jni_str!("java/lang/SecurityException"), jni_str!("read-only"))?;
            return Ok(JObject::null());
        }
        let Some(path) = path(env, &this, &uri)? else {
            env.throw_new(jni_str!("java/io/FileNotFoundException"), jni_str!("no such clip"))?;
            return Ok(JObject::null());
        };
        log::info!("provider: serving the clipboard image");
        let path = env.new_string(path.to_string_lossy())?;
        let file = env.new_object(jni_str!("java/io/File"), jni_sig!("(Ljava/lang/String;)V"), &[(&path).into()])?;
        env.call_static_method(
            jni_str!("android/os/ParcelFileDescriptor"),
            jni_str!("open"),
            jni_sig!("(Ljava/io/File;I)Landroid/os/ParcelFileDescriptor;"),
            &[(&file).into(), JValue::Int(MODE_READ_ONLY)],
        )?
        .l()
    })
    .resolve_with::<LogAndClear, _>(|| "ClipProvider.openFile")
}

/// OpenableColumns for the image: a display name and the size, as apps receiving a content
/// URI often ask for them.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_query<'caller>(
    mut env: EnvUnowned<'caller>,
    this: JObject<'caller>,
    uri: JObject<'caller>,
    projection: JObjectArray<'caller, JString<'caller>>,
    _selection: JString<'caller>,
    _selection_args: JObjectArray<'caller, JString<'caller>>,
    _sort_order: JString<'caller>,
) -> JObject<'caller> {
    env.with_env(|env| -> Result<JObject<'caller>> {
        let Some(path) = path(env, &this, &uri)? else { return Ok(JObject::null()) };
        let ext = path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        let size = std::fs::metadata(&path).map(|m| m.len() as i64).unwrap_or(0);
        let mut columns = Vec::new();
        if projection.is_null() {
            columns = vec![DISPLAY_NAME.to_string(), SIZE.to_string()];
        } else {
            for i in 0..projection.len(env)? {
                let c = projection.get_element(env, i)?;
                if let Some(c) = to_string(env, &c)?.filter(|c| c == DISPLAY_NAME || c == SIZE) {
                    columns.push(c);
                }
            }
        }
        let names = JObjectArray::<JString>::new(env, columns.len(), JString::null())?;
        let row = JObjectArray::<JObject>::new(env, columns.len(), JObject::null())?;
        for (i, c) in columns.iter().enumerate() {
            let name = env.new_string(c)?;
            names.set_element(env, i, &name)?;
            let value: JObject = if c == DISPLAY_NAME {
                env.new_string(format!("clipboard.{ext}"))?.into()
            } else {
                env.call_static_method(jni_str!("java/lang/Long"), jni_str!("valueOf"), jni_sig!("(J)Ljava/lang/Long;"), &[
                    JValue::Long(size),
                ])?
                .l()?
            };
            row.set_element(env, i, &value)?;
        }
        let cursor = env.new_object(jni_str!("android/database/MatrixCursor"), jni_sig!("([Ljava/lang/String;I)V"), &[
            (&names).into(),
            JValue::Int(1),
        ])?;
        env.call_method(&cursor, jni_str!("addRow"), jni_sig!("([Ljava/lang/Object;)V"), &[(&row).into()])?;
        Ok(cursor)
    })
    .resolve_with::<LogAndClear, _>(|| "ClipProvider.query")
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_insert<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _uri: JObject<'caller>,
    _values: JObject<'caller>,
) -> JObject<'caller> {
    JObject::null()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_update<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _uri: JObject<'caller>,
    _values: JObject<'caller>,
    _selection: JString<'caller>,
    _selection_args: JObjectArray<'caller, JString<'caller>>,
) -> jint {
    0
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_ClipProvider_delete<'caller>(
    _env: EnvUnowned<'caller>,
    _this: JObject<'caller>,
    _uri: JObject<'caller>,
    _selection: JString<'caller>,
    _selection_args: JObjectArray<'caller, JString<'caller>>,
) -> jint {
    0
}

/// The URI's file name, if it is one of ours.
fn name(env: &mut Env, uri: &JObject) -> Result<Option<String>> {
    let authority = env.call_method(uri, jni_str!("getAuthority"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    if to_string(env, &authority)?.as_deref() != Some(super::clipboard::AUTHORITY) {
        return Ok(None);
    }
    let path = env.call_method(uri, jni_str!("getPath"), jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
    Ok(to_string(env, &path)?.and_then(|p| p.strip_prefix('/').map(String::from)))
}

/// The stored image the URI names, if there is one.
fn path(env: &mut Env, this: &JObject, uri: &JObject) -> Result<Option<std::path::PathBuf>> {
    let Some(name) = name(env, uri)? else { return Ok(None) };
    let context = env.call_method(this, jni_str!("getContext"), jni_sig!("()Landroid/content/Context;"), &[])?.l()?;
    let cache = app::dir_path(env, &context, jni_str!("getCacheDir"))?;
    Ok(clip::image_path(std::path::Path::new(&cache), &name))
}
