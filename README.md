<img src="lan-mouse-tray/icons/app.svg" width="128" alt="Takobi, a white octopus on orange">

# Takobi

One keyboard and mouse for several computers, together with their sound, microphone and clipboard. Takobi is a fork of [Lan Mouse](https://github.com/feschber/lan-mouse) by Ferdinand Schober and contributors, which does the sharing of keyboard and mouse. It adds what we were missing with the keyboard on a Windows PC and a Mac next to it:

- **On/off button** in the macOS menu bar and the Windows notification area, in English and Portuguese ([more](#the-button))
- **Sound**: what the Mac plays comes out of the headset of the PC
- **Microphone**: programs on the Mac can use the headset microphone of the PC, which is only on while one of them listens
- **Keys on bad Wi-Fi**: keys and clicks are repeated until they are acknowledged, so a lost packet no longer swallows a key or leaves it pressed (offered to Lan Mouse in [#609](https://github.com/feschber/lan-mouse/pull/609))
- **Copy and paste** of text, and of files if you turn that on, based on [#555](https://github.com/feschber/lan-mouse/pull/555) by Mayank Bansal, and an option that makes Ctrl+C and Ctrl+V work on the Mac

## Before you try it
- We use it with one Mac (Apple silicon, macOS 27) and one Windows PC. On Linux it compiles and passes its tests, but nobody has used it there; sound, microphone and the button do not exist on Linux.
- The app needs macOS 14.4 or newer.
- What we merged from Lan Mouse on 29 December 2026 has been in use on our two computers only since that day.
- Sound only goes from a Mac to Windows, the microphone only from Windows to a Mac.
- There are no downloads, you build it yourself. macOS therefore asks for the permissions again after every build.
- It also connects to the original Lan Mouse 0.12, but needs this version on both devices for everything listed above.

Everything else works as in Lan Mouse and is described in [its manual](LAN-MOUSE.md): Linux, key bindings, hooks and more.

## Build and install
You need [Rust](https://rustup.rs) and a copy of this repository. The commands run in its directory.

### Mac
1. `brew install librsvg`, then `build-aux/macos-app.sh /Applications` builds `Takobi.app` there.
2. Write the configuration below to `~/.config/lan-mouse/config.toml` and open the app. The programs and the configuration keep the names they have in Lan Mouse.
3. Click its icon in the menu bar, then "Permission missing. Open Settings…". Add Takobi with **+**. On macOS 27, choose **Override System Protections** in the next step and confirm all warnings, otherwise it disappears from the list again. Do the same for Input Monitoring.

These permissions allow the app to control the whole Mac, which is what moving its cursor and typing on it takes.

### Windows
1. `cargo build --release --no-default-features -p lan-mouse -p lan-mouse-tray`
2. Put `lan-mouse.exe` and `lan-mouse-tray.exe` from `target\release` in one directory, with the configuration below as `config.toml`.
3. Open `lan-mouse-tray.exe` and allow it in the firewall, for private networks.

We build the Windows programs on the Mac, with `brew install mingw-w64`, `rustup target add x86_64-pc-windows-gnu` and `--target x86_64-pc-windows-gnu`.

### Configuration
Each device has to trust the fingerprint of the other one. After the first start it is in the log of the device, in the line `fingerprint of this device` (`~/Library/Logs/Takobi/app.log` or `%LOCALAPPDATA%\lan-mouse\logs\app.log`).

On the Mac:
```toml
sound = true
microphone = true
# Ctrl of the PC keyboard acts as Cmd, the Windows key as Control
ctrl_as_cmd = true

[authorized_fingerprints]
"<fingerprint of the PC>" = "pc"
```

On the PC:
```toml
sound = true
microphone = true

[authorized_fingerprints]
"<fingerprint of the Mac>" = "mac"

[[clients]]
# the side of the screen where the Mac is: left, right, top or bottom
position = "left"
hostname = "my-mac.local"
activate_on_startup = true
```

Turn Takobi off and on again after a change of `sound`, `microphone` or `ctrl_as_cmd`. These settings are optional, and go above the first line in brackets:

```toml
# share copied text, up to 1 MiB (default: true)
clipboard = true
# send copied files too, ready to paste on the other device. Set it on both devices
# (default: false, as large copies compete with keyboard and mouse for the network)
file_transfer = true
# copied files larger than this in total, in MiB, are not sent (default: 2048)
file_auto_limit_mb = 2048
# where received files are stored (default: Downloads/Takobi)
download_dir = "/Users/me/Desktop"
```

Clipboard and files use TCP on the same port as everything else, 4242. It is enough if one of the two devices accepts the connection. The other settings are those of [Lan Mouse](LAN-MOUSE.md#configuration).

### The button
Takobi (`lan-mouse-tray`) starts the `lan-mouse` program next to it, restarts it if it fails, and stops it when you turn it off or quit. It uses the `config.toml` next to it if there is one, otherwise the one in the default location. The octopus is awake when it is on and asleep when it is off. "Open at login" is in the same menu.

### Microphone driver
Programs on the Mac see the microphone of the PC through a virtual one. It is [BlackHole](https://github.com/ExistentialAudio/BlackHole) by Existential Audio (GPL-3.0) under another name, and building it takes Xcode:

```sh
build-aux/macos-microphone.sh target
sudo ditto target/LanMouseMicrophone.driver /Library/Audio/Plug-Ins/HAL/LanMouseMicrophone.driver
sudo killall coreaudiod
```

Then choose "Takobi Microphone" in the program that should hear you. To remove it, delete that directory in `/Library/Audio/Plug-Ins/HAL` and restart the Mac.

## License
GPL-3.0-or-later, like Lan Mouse. Please report problems with this version here and not to Lan Mouse.
