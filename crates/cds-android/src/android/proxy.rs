//! Rust implementations of Java interfaces, through `java.lang.reflect.Proxy`.
//!
//! [`proxy`] stores a closure in a registry and builds a Proxy whose InvocationHandler is a
//! `NativeHandler` carrying the closure's id in its `ptr` field. Java calls on the proxy land in
//! `NativeHandler.invoke` below, on whatever thread Java calls from (often a binder thread),
//! and run the closure there with that thread's env.
//!
//! Lifetime: the closure stays registered until [`release`] is called with the proxy (when the
//! listener is unregistered, or from inside the call for one-shot callbacks). Java may still
//! call a released proxy; such calls are logged and get a default return value.

use std::sync::Arc;

use jni::errors::{Error, Result};
use jni::objects::{JClass, JObject, JObjectArray, JString};
use jni::sys::jlong;
use jni::{Env, EnvUnowned, JValue, jni_sig, jni_str};

use super::app;
use super::jni_util::{LogAndClear, log_error};
use crate::registry::Registry;

/// One call on a proxy.
pub struct Call<'a, 'local> {
    /// The proxy object the method was called on.
    pub proxy: &'a JObject<'local>,
    /// The `java.lang.reflect.Method`.
    pub method: &'a JObject<'local>,
    /// The method's name, e.g. `onServiceFound`.
    pub name: &'a str,
    /// The arguments (null when the method takes none); primitives arrive boxed.
    pub args: &'a JObjectArray<'local>,
}

impl<'local> Call<'_, 'local> {
    /// Argument `i`, or null if there is no such argument.
    pub fn arg(&self, env: &mut Env<'local>, i: usize) -> Result<JObject<'local>> {
        if self.args.is_null() || i >= self.args.len(env)? {
            return Ok(JObject::null());
        }
        self.args.get_element(env, i)
    }
}

/// A proxy's Rust side. It must return what the Java method returns: null for `void`, a boxed
/// value for primitives (see [`default_return`] and [`boxed_bool`]).
pub type Handler =
    dyn for<'local> Fn(&mut Env<'local>, &Call<'_, 'local>) -> Result<JObject<'local>> + Send + Sync;

static HANDLERS: Registry<Handler> = Registry::new();

/// Builds an object implementing `interface` (e.g. `android.net.nsd.NsdManager$DiscoveryListener`)
/// whose methods all run `handler`.
pub fn proxy<'local, F>(env: &mut Env<'local>, interface: &JClass, handler: F) -> Result<JObject<'local>>
where
    F: for<'l> Fn(&mut Env<'l>, &Call<'_, 'l>) -> Result<JObject<'l>> + Send + Sync + 'static,
{
    let app = app::get().ok_or(Error::NullPtr("app not initialized"))?;
    let id = HANDLERS.insert(Arc::new(handler));
    let made = env.with_local_frame_returning_local::<_, JObject, _>(8, |env| {
        let native = env.new_object(app.native_handler_class(), jni_sig!("(J)V"), &[JValue::Long(id)])?;
        let interfaces = JObjectArray::<JClass>::new(env, 1, interface)?;
        env.call_static_method(
            jni_str!("java/lang/reflect/Proxy"),
            jni_str!("newProxyInstance"),
            jni_sig!(
                "(Ljava/lang/ClassLoader;[Ljava/lang/Class;Ljava/lang/reflect/InvocationHandler;)Ljava/lang/Object;"
            ),
            &[app.class_loader().into(), (&interfaces).into(), (&native).into()],
        )?
        .l()
    });
    if made.is_err() {
        HANDLERS.remove(id);
    }
    made
}

/// Unregisters the closure behind `proxy` (a proxy made by [`proxy`]); later calls on it do
/// nothing. Releasing twice, or releasing another kind of object, is harmless.
pub fn release(env: &mut Env, proxy: &JObject) -> Result<()> {
    let app = app::get().ok_or(Error::NullPtr("app not initialized"))?;
    env.with_local_frame(4, |env| {
        let handler = env
            .call_static_method(
                jni_str!("java/lang/reflect/Proxy"),
                jni_str!("getInvocationHandler"),
                jni_sig!("(Ljava/lang/Object;)Ljava/lang/reflect/InvocationHandler;"),
                &[proxy.into()],
            )?
            .l()?;
        if !env.is_instance_of(&handler, app.native_handler_class())? {
            return Ok(());
        }
        let id = env.get_field(&handler, jni_str!("ptr"), jni_sig!("J"))?.j()?;
        env.set_field(&handler, jni_str!("ptr"), jni_sig!("J"), JValue::Long(0))?;
        HANDLERS.remove(id);
        Ok(())
    })
}

/// How many proxies are registered (for leak checks in logs).
pub fn live() -> usize {
    HANDLERS.len()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hackindroid_cds_NativeHandler_invoke<'caller>(
    mut env: EnvUnowned<'caller>,
    this: JObject<'caller>,
    proxy: JObject<'caller>,
    method: JObject<'caller>,
    args: JObjectArray<'caller>,
) -> JObject<'caller> {
    env.with_env(|env| -> Result<JObject<'caller>> {
        let id: jlong = env.get_field(&this, jni_str!("ptr"), jni_sig!("J"))?.j()?;
        let name = string_of(env, &method, jni_str!("getName"))?;
        let declaring =
            env.call_method(&method, jni_str!("getDeclaringClass"), jni_sig!("()Ljava/lang/Class;"), &[])?.l()?;
        if string_of(env, &declaring, jni_str!("getName"))? == "java.lang.Object" {
            // Proxy routes only hashCode, equals and toString here from Object.
            return object_method(env, id, &name, &proxy, &args, &method);
        }
        let Some(handler) = HANDLERS.get(id) else {
            log::warn!("proxy: {name} called on released handler {id}");
            return default_return(env, &method);
        };
        let call = Call { proxy: &proxy, method: &method, name: &name, args: &args };
        match handler(env, &call) {
            Ok(ret) => Ok(ret),
            Err(e) => {
                // Don't throw into the framework's callback thread: log, clear, return a default.
                log_error(env, &format!("proxy: {name}"), e);
                default_return(env, &method)
            }
        }
    })
    .resolve_with::<LogAndClear, _>(|| "NativeHandler.invoke")
}

fn object_method<'local>(
    env: &mut Env<'local>,
    id: jlong,
    name: &str,
    proxy: &JObject,
    args: &JObjectArray<'local>,
    method: &JObject,
) -> Result<JObject<'local>> {
    match name {
        "hashCode" => {
            let hash = env
                .call_static_method(
                    jni_str!("java/lang/System"),
                    jni_str!("identityHashCode"),
                    jni_sig!("(Ljava/lang/Object;)I"),
                    &[proxy.into()],
                )?
                .i()?;
            boxed_int(env, hash)
        }
        "equals" => {
            let other = if args.is_null() || args.len(env)? == 0 {
                JObject::null()
            } else {
                args.get_element(env, 0)?
            };
            let same = env.is_same_object(proxy, &other)?;
            boxed_bool(env, same)
        }
        "toString" => Ok(env.new_string(format!("cds.NativeHandler#{id}"))?.into()),
        _ => default_return(env, method),
    }
}

/// The value a call returns when Rust has nothing to say: null for `void` and object return
/// types, a boxed zero or `false` for primitives (a null there would throw in the caller).
pub fn default_return<'local>(env: &mut Env<'local>, method: &JObject) -> Result<JObject<'local>> {
    let ret = env.call_method(method, jni_str!("getReturnType"), jni_sig!("()Ljava/lang/Class;"), &[])?.l()?;
    let ret = string_of(env, &ret, jni_str!("getName"))?;
    let (class, sig, value) = match ret.as_str() {
        "boolean" => return boxed_bool(env, false),
        "int" => return boxed_int(env, 0),
        "long" => (jni_str!("java/lang/Long"), jni_sig!("(J)Ljava/lang/Long;"), JValue::Long(0)),
        "short" => (jni_str!("java/lang/Short"), jni_sig!("(S)Ljava/lang/Short;"), JValue::Short(0)),
        "byte" => (jni_str!("java/lang/Byte"), jni_sig!("(B)Ljava/lang/Byte;"), JValue::Byte(0)),
        "char" => (jni_str!("java/lang/Character"), jni_sig!("(C)Ljava/lang/Character;"), JValue::Char(0)),
        "float" => (jni_str!("java/lang/Float"), jni_sig!("(F)Ljava/lang/Float;"), JValue::Float(0.0)),
        "double" => (jni_str!("java/lang/Double"), jni_sig!("(D)Ljava/lang/Double;"), JValue::Double(0.0)),
        _ => return Ok(JObject::null()),
    };
    env.call_static_method(class, jni_str!("valueOf"), sig, &[value])?.l()
}

pub fn boxed_bool<'local>(env: &mut Env<'local>, value: bool) -> Result<JObject<'local>> {
    env.call_static_method(
        jni_str!("java/lang/Boolean"),
        jni_str!("valueOf"),
        jni_sig!("(Z)Ljava/lang/Boolean;"),
        &[JValue::Bool(value)],
    )?
    .l()
}

pub fn boxed_int<'local>(env: &mut Env<'local>, value: i32) -> Result<JObject<'local>> {
    env.call_static_method(
        jni_str!("java/lang/Integer"),
        jni_str!("valueOf"),
        jni_sig!("(I)Ljava/lang/Integer;"),
        &[JValue::Int(value)],
    )?
    .l()
}

/// Calls a `()Ljava/lang/String;` method and converts the result ("" for null).
fn string_of(env: &mut Env, obj: &JObject, method: &jni::strings::JNIStr) -> Result<String> {
    env.with_local_frame(2, |env| {
        let s = env.call_method(obj, method, jni_sig!("()Ljava/lang/String;"), &[])?.l()?;
        if s.is_null() {
            return Ok(String::new());
        }
        env.cast_local::<JString>(s)?.try_to_string(env)
    })
}
