//! Writes an Android `classes.dex` for stub classes, so the app needs no Java source.
//!
//! Every generated class is a thin shell: its constructors call a super constructor and store
//! the remaining arguments in fields, and every other method is `native`, implemented in Rust
//! and found by the standard JNI symbol name (`Java_<package>_<Class>_<method>`).
//!
//! Names use the dex/JNI form: classes are `org/hackindroid/cds/CdsService`, types are
//! descriptors (`J`, `Ljava/lang/String;`, `[B`), methods are descriptors (`(Landroid/content/Intent;II)I`).

/// One generated class.
#[derive(Clone, Debug)]
pub struct Class {
    /// Binary name, e.g. `org/hackindroid/cds/CdsService`.
    pub name: &'static str,
    /// Binary name of the superclass, e.g. `android/app/Service` or `java/lang/Object`.
    pub superclass: &'static str,
    /// Binary names of implemented interfaces, e.g. `java/lang/reflect/InvocationHandler`.
    pub interfaces: Vec<&'static str>,
    /// When set, a static initializer runs `System.loadLibrary(name)`, e.g. `cds_android`.
    pub load_library: Option<&'static str>,
    /// Instance fields, all `public`.
    pub fields: Vec<Field>,
    /// Public constructors. Empty means one `()V` constructor calling `super()`.
    pub constructors: Vec<Constructor>,
    /// Native methods.
    pub methods: Vec<NativeMethod>,
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: &'static str,
    /// Type descriptor, e.g. `J`.
    pub ty: &'static str,
}

/// `public <init>(params)`: calls the super constructor with the first parameters (as many as
/// `super_descriptor` takes, in order), then stores each remaining parameter, in order, in the
/// field named at the same position in `store`.
#[derive(Clone, Debug)]
pub struct Constructor {
    /// e.g. `(J)V`.
    pub descriptor: &'static str,
    /// e.g. `()V`.
    pub super_descriptor: &'static str,
    /// Field names for the parameters left after the super call.
    pub store: Vec<&'static str>,
}

#[derive(Clone, Debug)]
pub struct NativeMethod {
    pub name: &'static str,
    /// e.g. `(Landroid/content/Intent;II)I`.
    pub descriptor: &'static str,
    pub is_static: bool,
}

/// Writes one dex file (format 035, so every supported Android loads it) holding `classes`.
///
/// Panics if a class is malformed (bad descriptor, a constructor whose parameters don't match
/// its super constructor or its fields, duplicate members): the classes are fixed at build time,
/// so a mistake is a bug to fix, not an error to handle.
pub fn write_dex(classes: &[Class]) -> Vec<u8> {
    writer::write(classes)
}

mod writer;
