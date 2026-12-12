//! Packs the real manifest and dex with a stand-in .so and, when the Android SDK is around,
//! checks the APK with zipalign, apksigner and aapt2, and the attribute table against
//! android.jar. Without the SDK only the Rust side is tested.

use super::*;

fn sdk() -> Option<PathBuf> {
    ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .iter()
        .filter_map(|v| std::env::var_os(v).map(PathBuf::from))
        .chain([PathBuf::from("/opt/homebrew/share/android-commandlinetools")])
        .find(|p| p.join("build-tools").is_dir())
}

fn newest(dir: PathBuf) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).collect();
    dirs.sort();
    dirs.pop()
}

fn tool(name: &str, args: &[&str], path: &Path) -> String {
    let Some(tools) = sdk().and_then(|s| newest(s.join("build-tools"))) else { unreachable!() };
    let out = Command::new(tools.join(name)).args(args).arg(path).output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{name} {args:?} failed:\n{text}");
    text
}

/// A minimal ELF64 header with one PT_LOAD segment aligned to `align`.
fn elf(align: u64) -> Vec<u8> {
    let mut e = vec![0u8; 0x40 + 0x38];
    e[..6].copy_from_slice(b"\x7fELF\x02\x01");
    e[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
    e[0x36..0x38].copy_from_slice(&0x38u16.to_le_bytes());
    e[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
    e[0x40..0x44].copy_from_slice(&1u32.to_le_bytes());
    e[0x40 + 0x30..0x40 + 0x38].copy_from_slice(&align.to_le_bytes());
    e
}

fn manifest_source() -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../cds-android/AndroidManifest.xml")).unwrap()
}

#[test]
fn version_codes() {
    assert_eq!(version_code("0.1.0"), Ok(1000));
    assert_eq!(version_code("1.2.3"), Ok(1_002_003));
    assert_eq!(version_code("0.2.0-beta.1"), Ok(2000));
    assert!(version_code("1.1000.0").is_err());
    assert!(version_code("1.2").is_err());
}

#[test]
fn page_alignment() {
    assert!(check_page_alignment(&elf(0x4000)).is_ok());
    assert!(check_page_alignment(&elf(0x1000)).is_err());
    assert!(check_page_alignment(b"MZ").is_err());
}

#[test]
fn manifest_fields() {
    let xml = manifest_source();
    let bin = manifest(&xml, true).unwrap();
    let has = |s: &str| bin.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(has(stubs::PACKAGE) && has(VERSION) && has("uses-sdk") && has("extractNativeLibs"));
    assert!(!has("debuggable"));
    assert!(manifest(&xml, false).unwrap().windows(10).any(|w| w == b"debuggable"));
}

#[test]
fn apk_passes_sdk_tools() {
    let xml = manifest_source();
    let mut so = elf(0x4000);
    so.resize(100_000, 7);
    let apk = package(&xml, &so, false, &sign::Key::generate("test")).unwrap();
    let dir = std::env::temp_dir().join(format!("xtask-apk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.apk");
    std::fs::write(&path, &apk).unwrap();
    if sdk().is_none() {
        eprintln!("Android SDK not found; skipping zipalign, apksigner and aapt2");
        return;
    }

    let zipalign = tool("zipalign", &["-c", "-P", "16", "-v", "4"], &path);
    assert!(zipalign.contains("Verification successful"), "{zipalign}");
    let apksigner = tool("apksigner", &["verify", "-v", "--min-sdk-version", "31"], &path);
    assert!(apksigner.contains("Verified using v2 scheme (APK Signature Scheme v2): true"), "{apksigner}");
    // Java's own warnings about apksigner loading conscrypt don't concern the APK.
    let java = ["estricted method", "java.lang.System::loadLibrary", "native access", "native-access"];
    let ours = |l: &&str| l.starts_with("WARNING") && !java.iter().any(|j| l.contains(j));
    assert_eq!(apksigner.lines().filter(ours).count(), 0, "{apksigner}");

    let badging = tool("aapt2", &["dump", "badging"], &path);
    for want in [
        format!("package: name='{}' versionCode='{}'", stubs::PACKAGE, version_code(VERSION).unwrap()),
        format!("versionName='{VERSION}'"),
        "minSdkVersion:'31'".into(),
        "targetSdkVersion:'36'".into(),
        "application-debuggable".into(),
        "launchable-activity: name='android.app.NativeActivity'".into(),
        "uses-permission: name='android.permission.FOREGROUND_SERVICE_CONNECTED_DEVICE'".into(),
        "native-code: 'arm64-v8a'".into(),
    ] {
        assert!(badging.contains(&want), "badging lacks {want:?}:\n{badging}");
    }

    let tree = tool("aapt2", &["dump", "xmltree", "--file", "AndroidManifest.xml"], &path);
    for want in [
        "A: http://schemas.android.com/apk/res/android:foregroundServiceType(0x01010599)=0x00000010",
        "A: http://schemas.android.com/apk/res/android:launchMode(0x0101001d)=2",
        "A: http://schemas.android.com/apk/res/android:extractNativeLibs(0x010104ea)=false",
        "A: http://schemas.android.com/apk/res/android:theme(0x01010000)=@0x01030010",
        "A: http://schemas.android.com/apk/res/android:scheme(0x01010027)=\"cds\"",
        "A: http://schemas.android.com/apk/res/android:value(0x01010024)=\"cds_android\"",
    ] {
        assert!(tree.contains(want), "xmltree lacks {want:?}:\n{tree}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Every framework resource the manifest may reference has the id android.jar gives it.
#[test]
fn framework_refs_match_android_jar() {
    let Some(sdk) = sdk() else { return };
    let jar = sdk.join(format!("platforms/android-{TARGET_SDK}/android.jar"));
    if !jar.exists() {
        eprintln!("{} not found; skipping", jar.display());
        return;
    }
    let dump = tool("aapt2", &["dump", "resources"], &jar);
    for &(name, id) in axml::framework_refs() {
        let header = format!("resource 0x{id:08x} {name} PUBLIC");
        assert!(dump.lines().any(|l| l.trim() == header), "android.jar has no {header}");
    }
}

/// Every attribute in axml's table has the id, format and values android.jar gives it.
#[test]
fn attribute_table_matches_android_jar() {
    let Some(sdk) = sdk() else { return };
    let jar = sdk.join(format!("platforms/android-{TARGET_SDK}/android.jar"));
    if !jar.exists() {
        eprintln!("{} not found; skipping", jar.display());
        return;
    }
    let dump = tool("aapt2", &["dump", "resources"], &jar);
    let lines: Vec<&str> = dump.lines().collect();
    for (name, id, kind) in axml::attrs() {
        let header = format!("resource 0x{id:08x} attr/{name} PUBLIC");
        let at = lines.iter().position(|l| l.trim().starts_with(&header));
        let Some(at) = at else { panic!("android.jar has no {header}") };
        let format = lines[at + 1].trim();
        let mut values: Vec<(String, u32)> = lines[at + 2..]
            .iter()
            .take_while(|l| l.starts_with("        ") && !l.trim().starts_with("resource 0x"))
            .filter_map(|l| {
                let (n, v) = l.trim().split_once('=')?;
                let v = u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()?;
                Some((n.split('(').next()?.to_string(), v))
            })
            .collect();
        values.sort();
        let (want_format, mut ours) = kind;
        let format = format.split_whitespace().find_map(|t| t.strip_prefix("type=")).unwrap_or_default();
        assert_eq!(format, want_format, "{name}");
        ours.sort();
        assert_eq!(values, ours, "{name}");
    }
}
