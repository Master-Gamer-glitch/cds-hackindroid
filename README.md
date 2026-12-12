# cds

**Apple's cross-device services for Android, with the Mac as relay.** Universal clipboard, AirPods popup and switching, Handoff, and the phone as the Mac's camera and mic. The iPhone needs no app: it uses Apple's own Continuity with the Mac (same Apple ID).

## What it does

Work in progress. The four parts are coming, in this order:

1. **Universal clipboard.** Copy on the Mac or iPhone, paste on the phone, and back. Text and images.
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

Then pair them: run `cds pair` on the Mac, scan the QR code with the phone's camera, and tap **Pair** if the phone shows the same code as the Mac. Same Wi-Fi only.

## Use

| From → To | How |
| --- | --- |
| Mac or iPhone → phone | Copy. It's on the phone's clipboard. (iPhone needs the Mac's Apple ID and Handoff on.) |
| Phone → Mac and iPhone | Copy, then the **Send clipboard** tile in Quick Settings, the button on cds's notification, or Share → **cds**. Opening cds sends it too. |

Android only lets the app on screen read the clipboard, so sending from the phone takes one tap. Copies from password managers stay on the Mac.

## Options

| Command / flag | Does |
| --- | --- |
| `cds pair [--link]` | QR code to pair a phone (`--link` also prints it as text). |
| `cds devices` | Paired phones and whether they're connected. |
| `cds unpair <name>` | Forget a phone. |
| `--no-clipboard` | Don't share the clipboard. |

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

- Feature: `cds` runs on the Mac and announces itself on the Wi-Fi. `cds pair` shows a QR code that pairs an Android phone; `cds devices` lists paired phones and `cds unpair` forgets one. It uses about 2 MB of memory.
- Security: A pairing code works once and for 10 minutes. Paired devices talk end-to-end encrypted and each checks the other's key; the Mac doesn't answer devices it hasn't paired with.
- Feature: The Android app runs in the background with a status notification, and starts again after a reboot or an update.
- Enhancement: The Android app is built from Rust alone (`cargo xtask apk`), with no Java or Gradle.
- Feature: The phone pairs with the Mac by scanning the `cds pair` QR code (or opening its link, or copying it), after asking and showing a code to compare with the Mac's. It stays connected, finds the Mac again through Bonjour when its address changes, and retries as soon as the network comes back.
- Feature: Universal clipboard: text and images copied on the Mac, or on an iPhone with the same Apple ID, land on the phone's clipboard. The phone sends its clipboard with a Quick Settings tile, a notification button, Share → cds, or by opening cds. Copies from password managers stay on the Mac; `--no-clipboard` turns it off.
- Security: The phone's keys are kept out of Android backups. The Mac limits connections that haven't proved a key (32 at once, 4 per address) and keeps running when it runs out of file handles.
- Docs: The README says what cds will do, how to run a release on the Mac and the phone, and how to build both.

</details>

## License

GPL-3.0-only. Apple, AirPods, AirDrop, Handoff and Continuity are trademarks of Apple Inc. Android is a trademark of Google LLC. cds isn't affiliated with either.
