# CLAUDE.md

cds (cds-hackindroid) brings Apple's cross-device services to Android, with the Mac as relay: universal clipboard, AirPods popup/signals/switching, Handoff, Continuity Camera and mic. The iPhone needs no app: it talks to the Mac through Apple's own Continuity (same Apple ID only), and cds bridges the Mac and Android.

## Rules

- **Rust only.** No Java, Kotlin, Swift or Objective-C source. Android framework classes the app must subclass are generated as dex by `crates/dexgen` from `crates/cds-android/stubs.rs`; their methods are `native` and implemented in Rust. Build tools from the Android SDK/NDK are fine.
- **Light.** The Mac daemon targets < 10 MB RSS and near-zero idle CPU: tokio current-thread runtime, no polling faster than needed, no big dependencies when a small one or 50 lines will do. Same for the Android library.
- **Commits** follow the DropBridge fork's style: imperative subject (no `feat:` prefixes), a body that says why, and a `Tested:` line saying what it was tested on. No `Co-Authored-By` or other attribution lines. One change per commit.
- **Changelog:** every user-visible change adds an entry in README.md's Changelog under `### vX.Y.Z`, starting with `Breaking:`, `Feature:`, `Enhancement:`, `Fix:`, `Security:` or `Docs:` (`.github/release-notes.sh` fails on untyped entries).
- **README** stays short, like DropBridge's: what it does, run, use, options, troubleshooting, changelog.

## Layout

| Crate | What |
| --- | --- |
| `crates/cds` | Mac daemon and CLI, binary `cds` (macOS 26+, universal). |
| `crates/cds-proto` | Pairing, Noise encryption, framing, messages, discovery. Shared by both sides; no platform code. |
| `crates/cds-android` | Android app: cdylib `libcds_android.so`, `android.app.NativeActivity` UI, `stubs.rs` (classes dexgen generates), `AndroidManifest.xml`. Only builds for `aarch64-linux-android`. |
| `crates/dexgen` | Writes `classes.dex` for stub classes (see its lib.rs for the contract). |
| `crates/xtask` | `cargo xtask apk`: builds the .so with the NDK, generates the dex, compiles the manifest, packs, aligns and signs the APK, all in Rust. |

Android package `org.hackindroid.cds`, native library `cds_android`. Natives are found by JNI symbol name, `Java_org_hackindroid_cds_<Class>_<method>`.

## Toolchain on this Mac

- Android SDK: `/opt/homebrew/share/android-commandlinetools` (build-tools 37.0.0, platforms;android-36, NDK 30.0.16248370 in `ndk/`). `dexdump`, `aapt2` and `apksigner` in build-tools are for checking output only.
- Rust targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `aarch64-linux-android`.
- Test devices: Samsung Galaxy Tab S9 FE+ (Android, not rooted), iPhone on iOS 26, this Mac (arm64), AirPods Pro 3.

## Commands

```sh
cargo test --workspace --locked          # host crates (cds-android is not a default member)
cargo xtask apk [--release] [--install]  # build the APK, optionally adb install it
```
