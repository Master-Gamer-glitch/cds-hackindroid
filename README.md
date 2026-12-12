# cds

**Apple's cross-device services for Android, with the Mac as relay.** Universal clipboard, AirPods popup and switching, Handoff, and the phone as the Mac's camera and mic. The iPhone needs no app: it uses Apple's own Continuity with the Mac (same Apple ID).

## What it does

Work in progress. The four parts are coming, in this order:

1. **Universal clipboard.** Copy on the Android phone, paste on the Mac or the iPhone, and back. *(coming)*
2. **AirPods.** The connect popup and battery levels on Android, switching between your devices, and noise control. *(coming)*
3. **Handoff.** Pick up on one device what you were doing on another. *(coming)*
4. **Camera and mic.** The Android phone as the Mac's camera and microphone. *(coming)*

## Run

On the Mac (macOS 26 or later): download `cds` from [Releases](https://github.com/Master-Gamer-glitch/cds-hackindroid/releases) and unpack it:

```sh
tar -xzf cds-v*-macos-universal.tar.gz
xattr -d com.apple.quarantine cds   # unsigned: macOS blocks downloaded binaries otherwise
./cds                               # keep it running
```

On the phone: install `cds-v*-android.apk` from the same release (allow installs from your browser or file manager when Android asks).

Then pair them: run `cds pair` on the Mac and scan the QR code it shows with the phone's camera. Pairing is still being built, so this step doesn't work yet.

## Build

```sh
cargo build --release -p cds        # the Mac daemon: ./target/release/cds
```

The APK needs the Android NDK (r30) and the Rust target:

```sh
rustup target add aarch64-linux-android
export ANDROID_NDK_HOME=~/Library/Android/sdk/ndk/30.0.16248370   # or set ANDROID_HOME
cargo xtask apk --release           # add --install to adb install it
```

Without `CDS_APK_KEY` and `CDS_APK_CERT` (paths to a PKCS#8 PEM key and an X.509 PEM certificate), the APK is signed with a generated debug key.

Development: `cargo test --workspace`.

## Changelog

<details>
<summary><b>v0.1.0</b></summary>

### v0.1.0

</details>

## License

GPL-3.0-only. Apple, AirPods, AirDrop, Handoff and Continuity are trademarks of Apple Inc. Android is a trademark of Google LLC. cds isn't affiliated with either.
