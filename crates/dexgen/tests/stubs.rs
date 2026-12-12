//! Writes dex files and, when the Android SDK is around, checks them with `dexdump` (structure,
//! checksum) and `d8` (a strict parser: it re-dexes the file). Without the SDK only the writing
//! is tested. Set DEXGEN_KEEP=1 to keep the files.

use std::path::PathBuf;
use std::process::Command;

use dexgen::{Class, Constructor, Field, NativeMethod};

#[allow(dead_code)]
#[path = "../../cds-android/stubs.rs"]
mod stubs;

fn build_tools() -> Option<PathBuf> {
    let sdks = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(PathBuf::from))
        .chain([PathBuf::from("/opt/homebrew/share/android-commandlinetools")]);
    for sdk in sdks {
        let Ok(dirs) = std::fs::read_dir(sdk.join("build-tools")) else { continue };
        let mut dirs: Vec<PathBuf> = dirs.flatten().map(|e| e.path()).collect();
        dirs.sort();
        if let Some(d) = dirs.pop() {
            return Some(d);
        }
    }
    None
}

/// Writes `classes` and returns `dexdump -d`'s output, or None when the tools are missing.
fn write_and_check(name: &str, classes: &[Class]) -> Option<String> {
    let dex = dexgen::write_dex(classes);
    let dir = std::env::temp_dir().join(format!("dexgen-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("classes.dex");
    std::fs::write(&path, &dex).unwrap();
    let result = check(&dir, &path);
    if std::env::var_os("DEXGEN_KEEP").is_some() {
        eprintln!("kept {}", path.display());
    } else {
        std::fs::remove_dir_all(&dir).ok();
    }
    result
}

fn check(dir: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let Some(tools) = build_tools() else {
        eprintln!("Android build-tools not found; skipping dexdump and d8");
        return None;
    };
    let out = Command::new(tools.join("dexdump")).arg("-d").arg(path).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && !err.contains("ERROR"), "dexdump failed:\n{text}\n{err}");

    if Command::new("java").arg("-version").output().is_ok_and(|o| o.status.success()) {
        let d8_out = dir.join("d8");
        std::fs::create_dir_all(&d8_out).unwrap();
        let out = Command::new(tools.join("d8"))
            .args(["--min-api", "31", "--output"])
            .arg(&d8_out)
            .arg(path)
            .output()
            .unwrap();
        assert!(
            out.status.success() && out.stderr.is_empty(),
            "d8 rejected the dex:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    } else {
        eprintln!("java not found; skipping d8");
    }
    Some(text)
}

#[test]
fn stub_classes() {
    let Some(text) = write_and_check("stubs", &stubs::classes()) else { return };
    for want in [
        "Class descriptor  : 'Lorg/hackindroid/cds/CdsService;'",
        "Superclass        : 'Landroid/app/Service;'",
        "#0              : 'Ljava/lang/reflect/InvocationHandler;'",
        "name          : 'ptr'",
        "invoke-static {v0}, Ljava/lang/System;.loadLibrary:(Ljava/lang/String;)V",
        "invoke-direct {v0}, Ljava/lang/Object;.<init>:()V",
        "iput-wide v1, v0, Lorg/hackindroid/cds/NativeHandler;.ptr:J",
        "access        : 0x0101 (PUBLIC NATIVE)",
        "Superclass        : 'Landroid/net/ConnectivityManager$NetworkCallback;'",
        "invoke-direct {v0}, Landroid/net/ConnectivityManager$NetworkCallback;.<init>:()V",
    ] {
        assert!(text.contains(want), "dexdump output lacks {want:?}:\n{text}");
    }
}

/// Wide and many parameters (invoke-direct/range, moves to low registers), static natives,
/// every iput kind, and a subclass listed before its superclass.
#[test]
fn edge_cases() {
    let names = vec!["z", "b", "c", "s", "i", "f", "d", "o"];
    let types = ["Z", "B", "C", "S", "I", "F", "D", "[Ljava/lang/String;"];
    let fields = names.iter().zip(types).map(|(&name, ty)| Field { name, ty }).collect();
    let classes = [
        Class {
            name: "t/Sub",
            superclass: "t/Base",
            interfaces: vec!["java/lang/Runnable", "java/io/Closeable"],
            load_library: None,
            fields,
            constructors: vec![
                Constructor {
                    descriptor: "(JJJJJJJJZBCSIFD[Ljava/lang/String;)V",
                    super_descriptor: "(JJJJJJJJ)V",
                    store: names.clone(),
                },
                Constructor {
                    descriptor: "(ZBCSIFD[Ljava/lang/String;)V",
                    super_descriptor: "()V",
                    store: names,
                },
            ],
            methods: vec![
                NativeMethod { name: "run", descriptor: "()V", is_static: false },
                NativeMethod { name: "close", descriptor: "()V", is_static: false },
                NativeMethod { name: "make", descriptor: "(J[[I)Lt/Sub;", is_static: true },
            ],
        },
        Class {
            name: "t/Base",
            superclass: "t/Root",
            interfaces: vec![],
            load_library: Some("t\u{e9}st"),
            fields: vec![],
            constructors: vec![
                Constructor { descriptor: "()V", super_descriptor: "()V", store: vec![] },
                Constructor { descriptor: "(JJJJJJJJ)V", super_descriptor: "(JJJJJJJJ)V", store: vec![] },
            ],
            methods: vec![],
        },
    ];
    let Some(text) = write_and_check("edge", &classes) else { return };
    let range = |from: usize, class: &str| {
        let regs: Vec<String> = (from..from + 17).map(|r| format!("v{r}")).collect();
        format!("invoke-direct/range {{{}}}, L{class};.<init>:(JJJJJJJJ)V", regs.join(", "))
    };
    for want in [
        &range(3, "t/Base")[..],
        &range(0, "t/Root"),
        "move-object/from16 v0, v3",
        "move-wide/from16 v1, v26",
        "iput-wide v1, v0, Lt/Sub;.d:D",
        "iput-char v3, v0, Lt/Sub;.c:C",
        "access        : 0x0109 (PUBLIC STATIC NATIVE)",
        "const-string v0, \"t\u{e9}st\"",
    ] {
        assert!(text.contains(want), "dexdump output lacks {want:?}:\n{text}");
    }
    let base = text.find("'Lt/Base;'").unwrap();
    let sub = text.find("Class descriptor  : 'Lt/Sub;'").unwrap();
    assert!(base < sub, "superclass must be defined first");
}
