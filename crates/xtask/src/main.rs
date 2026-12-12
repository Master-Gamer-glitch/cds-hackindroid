//! `cargo xtask apk [--release] [--install] [--out <path>]`
//!
//! Builds the Android app without gradle or Java: the cds-android cdylib with the NDK's clang
//! as linker, classes.dex from stubs.rs with dexgen, the binary manifest from
//! crates/cds-android/AndroidManifest.xml, then a zip with the .so stored and 16 KiB aligned,
//! signed with APK Signature Scheme v2.
//!
//! The manifest gets its package, version and uses-sdk here. versionCode comes from the
//! workspace version MAJOR.MINOR.PATCH as MAJOR * 1_000_000 + MINOR * 1_000 + PATCH
//! (0.1.0 is 1000, 1.2.3 is 1002003), so MINOR and PATCH stay below 1000.
//!
//! The NDK is ANDROID_NDK_HOME, else the newest under $ANDROID_HOME/ndk,
//! $ANDROID_SDK_ROOT/ndk or /opt/homebrew/share/android-commandlinetools/ndk. The signing key
//! is CDS_APK_KEY (PKCS#8 PEM, EC P-256) with CDS_APK_CERT (X.509 PEM), else a debug key
//! created in ~/.config/cds/debug-apk.{key,crt}.

mod axml;
mod sign;
mod zip;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[allow(dead_code)]
#[path = "../../cds-android/stubs.rs"]
mod stubs;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MIN_SDK: u32 = 31;
const TARGET_SDK: u32 = 36;
const TARGET: &str = "aarch64-linux-android";
const ABI: &str = "arm64-v8a";
/// Android 15+ devices may use 16 KiB pages: the .so's segments and its zip entry align to it.
const PAGE: usize = 16384;
const USAGE: &str = "usage: cargo xtask apk [--release] [--install] [--out <path>]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let (release, install, out) = match args {
        [cmd, rest @ ..] if cmd == "apk" => {
            let (mut release, mut install, mut out) = (false, false, None);
            let mut rest = rest.iter();
            while let Some(a) = rest.next() {
                match a.as_str() {
                    "--release" => release = true,
                    "--install" => install = true,
                    "--out" => out = Some(PathBuf::from(rest.next().ok_or(USAGE)?)),
                    _ => return Err(format!("unknown argument {a}\n{USAGE}")),
                }
            }
            (release, install, out)
        }
        _ => return Err(USAGE.into()),
    };

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
    let target_dir = std::env::var_os("CARGO_TARGET_DIR").map_or(root.join("target"), PathBuf::from);
    let so_path = build_library(&root, &target_dir, release)?;
    let so = std::fs::read(&so_path).map_err(|e| format!("{}: {e}", so_path.display()))?;
    check_page_alignment(&so).map_err(|e| format!("{}: {e}", so_path.display()))?;

    let manifest_path = root.join("crates/cds-android/AndroidManifest.xml");
    let xml = std::fs::read_to_string(&manifest_path);
    let xml = xml.map_err(|e| format!("{}: {e}", manifest_path.display()))?;
    let (key, key_name) = sign::Key::load()?;
    let apk = package(&xml, &so, release, &key)?;

    let suffix = if release { "" } else { "-debug" };
    let out = out.unwrap_or_else(|| target_dir.join(format!("apk/cds-{VERSION}{suffix}.apk")));
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(&out, &apk).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("{} ({} KiB, signed with {key_name})", out.display(), apk.len() / 1024);

    if install {
        let status = Command::new("adb").args(["install", "-r"]).arg(&out).status();
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => return Err(format!("adb install failed ({s})")),
            Err(e) => return Err(format!("adb: {e}")),
        }
    }
    Ok(())
}

/// MAJOR.MINOR.PATCH (any -pre or +build suffix ignored) to MAJOR * 1e6 + MINOR * 1e3 + PATCH.
fn version_code(version: &str) -> Result<u32, String> {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let parts: Result<Vec<u32>, _> = core.split('.').map(str::parse).collect();
    let parts = parts.map_err(|_| format!("version {version:?} is not MAJOR.MINOR.PATCH"))?;
    match parts[..] {
        [major, minor, patch] if minor < 1000 && patch < 1000 && major < 2100 => {
            Ok(major * 1_000_000 + minor * 1000 + patch)
        }
        _ => Err(format!("version {version:?} does not fit a versionCode (MINOR and PATCH < 1000)")),
    }
}

/// Fills in what the build decides and compiles the manifest to binary XML.
fn manifest(xml: &str, release: bool) -> Result<Vec<u8>, String> {
    let mut root = axml::parse(xml)?;
    if root.name != "manifest" {
        return Err("AndroidManifest.xml: the root element must be <manifest>".into());
    }
    root.set("package", stubs::PACKAGE);
    root.set("android:versionCode", &version_code(VERSION)?.to_string());
    root.set("android:versionName", VERSION);
    root.set("android:compileSdkVersion", &TARGET_SDK.to_string());
    if root.child_mut("uses-sdk").is_none() {
        let uses_sdk = axml::Element { line: root.line, ..axml::Element::new("uses-sdk") };
        root.children.insert(0, uses_sdk);
    }
    let sdk = root.child_mut("uses-sdk").unwrap();
    sdk.set("android:minSdkVersion", &MIN_SDK.to_string());
    sdk.set("android:targetSdkVersion", &TARGET_SDK.to_string());
    let app = root.child_mut("application").ok_or("AndroidManifest.xml: no <application>")?;
    // The .so is stored uncompressed and page aligned, so it loads straight from the APK.
    app.set("android:extractNativeLibs", "false");
    if !release {
        app.set("android:debuggable", "true");
    }
    axml::compile(&root)
}

/// Builds the signed APK from the manifest source and the native library.
fn package(xml: &str, so: &[u8], release: bool, key: &sign::Key) -> Result<Vec<u8>, String> {
    let manifest = manifest(xml, release)?;
    let dex = dexgen::write_dex(&stubs::classes());
    let mut z = zip::Zip::new();
    z.add("AndroidManifest.xml", &manifest, zip::Method::Deflate);
    z.add("classes.dex", &dex, zip::Method::Store { align: 4 });
    z.add(&format!("lib/{ABI}/lib{}.so", stubs::LIBRARY), so, zip::Method::Store { align: PAGE });
    let (entries, central, eocd) = z.finish();
    Ok(sign::sign(&entries, &central, &eocd, key))
}

fn host_tag() -> &'static str {
    // The NDK ships x86_64 host binaries only; on Apple silicon they run under Rosetta or are
    // universal, but the directory keeps this name.
    if cfg!(target_os = "macos") {
        "darwin-x86_64"
    } else if cfg!(windows) {
        "windows-x86_64"
    } else {
        "linux-x86_64"
    }
}

fn find_ndk() -> Result<PathBuf, String> {
    let usable = |p: &Path| p.join("toolchains/llvm/prebuilt").join(host_tag()).join("bin").is_dir();
    if let Some(ndk) = std::env::var_os("ANDROID_NDK_HOME").map(PathBuf::from) {
        return match usable(&ndk) {
            true => Ok(ndk),
            false => Err(format!("ANDROID_NDK_HOME={} has no {} toolchain", ndk.display(), host_tag())),
        };
    }
    let sdks = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(PathBuf::from))
        .chain([PathBuf::from("/opt/homebrew/share/android-commandlinetools")]);
    for sdk in sdks {
        let Ok(dirs) = std::fs::read_dir(sdk.join("ndk")) else { continue };
        let version = |p: &PathBuf| -> Vec<u64> {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.split('.').map(|n| n.parse().unwrap_or(0)).collect()
        };
        let newest = dirs.flatten().map(|e| e.path()).filter(|p| usable(p)).max_by_key(version);
        if let Some(ndk) = newest {
            return Ok(ndk);
        }
    }
    Err("no Android NDK found: set ANDROID_NDK_HOME, or install one with sdkmanager \"ndk;<version>\"".into())
}

/// `cargo build`s cds-android for Android and returns the .so's path.
fn build_library(root: &Path, target_dir: &Path, release: bool) -> Result<PathBuf, String> {
    let ndk = find_ndk()?;
    let bin = ndk.join("toolchains/llvm/prebuilt").join(host_tag()).join("bin");
    let clang = bin.join(format!("{TARGET}{MIN_SDK}-clang"));
    if !clang.exists() {
        return Err(format!("{} not found", clang.display()));
    }
    let triple_env = TARGET.replace('-', "_");
    let cargo = std::env::var_os("CARGO").unwrap_or("cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(root)
        .args(["build", "--package", "cds-android", "--lib", "--target", TARGET])
        // Merged with any rustflags from cargo config rather than replacing them.
        .arg("--config")
        .arg(format!("target.{TARGET}.rustflags=[\"-C\", \"link-arg=-Wl,-z,max-page-size={PAGE}\"]"))
        .env(format!("CARGO_TARGET_{}_LINKER", triple_env.to_uppercase()), &clang)
        .env(format!("CC_{triple_env}"), &clang)
        .env(format!("CXX_{triple_env}"), bin.join(format!("{TARGET}{MIN_SDK}-clang++")))
        .env(format!("AR_{triple_env}"), bin.join("llvm-ar"));
    if release {
        cmd.arg("--release");
    }
    println!("building cds-android for {TARGET} with {}", ndk.display());
    let status = cmd.status().map_err(|e| format!("cargo: {e}"))?;
    if !status.success() {
        return Err(format!("cargo build of cds-android failed ({status})"));
    }
    let profile = if release { "release" } else { "debug" };
    Ok(target_dir.join(TARGET).join(profile).join(format!("lib{}.so", stubs::LIBRARY)))
}

/// Checks the ELF's loadable segments are aligned for 16 KiB pages.
fn check_page_alignment(elf: &[u8]) -> Result<(), String> {
    let u16_at = |o: usize| elf.get(o..o + 2).map(|b| u16::from_le_bytes(b.try_into().unwrap()));
    let u64_at = |o: usize| elf.get(o..o + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap()));
    if elf.get(..6) != Some(b"\x7fELF\x02\x01") {
        return Err("not a 64-bit little-endian ELF".into());
    }
    let bad = || "truncated ELF".to_string();
    let phoff = u64_at(0x20).ok_or_else(bad)? as usize;
    let (phentsize, phnum) = (u16_at(0x36).ok_or_else(bad)? as usize, u16_at(0x38).ok_or_else(bad)?);
    for i in 0..phnum as usize {
        let ph = phoff + i * phentsize;
        let p_type = elf.get(ph..ph + 4).ok_or_else(bad)?;
        let align = u64_at(ph + 0x30).ok_or_else(bad)?;
        if p_type == 1u32.to_le_bytes() && align < PAGE as u64 {
            return Err(format!("LOAD segment aligned to {align}, Android 15+ needs {PAGE}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
