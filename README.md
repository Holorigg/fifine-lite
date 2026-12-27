# FIFINE Lite

**English** · [Русский](README.ru.md)

FIFINE Lite controls FIFINE USB microphones and boom arm lighting from the desktop or system tray. It talks to the device over USB and runs independently of Genie.

[What's new in 0.3.7 and how to check your model](docs/0.3.7.md)

> Unofficial project, not affiliated with or endorsed by fifine.

![Mixer](docs/screenshots/mixer.png)

| Equalizer | Lighting |
|---|---|
| ![Equalizer](docs/screenshots/equalizer.png) | ![Lighting](docs/screenshots/lighting.png) |

## Features

- **Mixer** – microphone gain, headphone volume and monitor mix, mute, noise suppression,
  a live voice level meter, voice effects.
- **Equalizer** – 10 points for the microphone and for the headphone output, the presets
  from Genie, drag points on the curve or type exact values, import and export presets for Genie 1 and 2.
- **Studio** – record two voice clips of up to 8 seconds each for A/B playback and access model-specific controls.
- **Lighting** – the built-in effects (with your own labels for them), user lighting
  presets, a custom colour for the whole ring or for each LED, and animations: breathing,
  rainbow (with brightness control), gradient, comet, wave, sparkle and a voice-reactive
  level ring.
- **CLI shortcuts** – while FIFINE Lite is running (even in the tray), you can bind
  `fifine-lite --toggle-mute`, `--mute`, `--unmute`, or `--light-toggle` to keyboard
  macros, Stream Deck, or Wayland/Hyprland keybinds.
- **Several devices** – every recognized device that is plugged in appears in a
  picker; each model keeps its own lighting settings.
- **Tray** – closes to the tray, the icon turns red while the microphone is muted, the menu
  mutes without opening the window. Optional start with Windows.
- **English and Russian** – follows the Windows language (Russian on a Russian system,
  English everywhere else) and can be switched in the settings.

The window shows only what the connected model can do: a microphone without volume faders
or voice effects simply has no such controls.

## Supported devices

Detection (seeing the USB/HID device) and hardware-verified control are tracked separately:

| Model | Status | Controls |
|---|---|---|
| AM8 Pro (`3142:01A8`) | Verified on hardware | Everything above |
| AM9 (`3142:A009`) | Unverified on hardware | Mute, noise suppression, voice effects, EQ, lighting, direct monitoring and compatible Genie 2 levels |
| A9 (`3142:02A9`) | Unverified on hardware | Mute, noise suppression, voice effects, pickup pattern, EQ, lighting (11 built-in effects, BGR reversed) |
| A9 (`3142:01A9`) | Diagnostics only | [#5](https://github.com/Holorigg/fifine-lite/issues/5) · HID field details and a guided button trace. 02A9 commands are disabled |
| A8 Plus (`3142:0A80`) | Unverified on hardware | Lighting (custom colours and animations) |
| AM8 (`3142:A010`) | Beta | RGB on B5 0.7.4. Experimental DSP on 0.7.1 and 0.7.3 after a layout check. Linux USB fallback for MI_04 without hidraw |
| AM68 (`3142:0A68`) | Unverified on hardware | Mixer, EQ, lighting, automatic gain, output routing, reverb |
| BM88 Pro (`3142:0088`) | Beta (unverified on hardware) | All 36 LEDs: one colour, per-LED colours, breathing, rainbow, gradient |
| BM66 Pro (`3142:0066`) / BM38 (`3142:0038`) | Experimental | Lighting for 32 and 48 zones respectively |

Unverified and beta models are marked with a **β** next to the model name.

### Built-in Diagnostics

If your device is not detected or behaves unexpectedly, open **Settings → Diagnostics**
(or click **Diagnostics** directly on the **Not connected** banner). You do not need to
compile anything from source:

- Standard diagnostics is read-only and sends no active HID commands or audio capture.
- **Extended diagnostics** checks USB access and reads device status in one click.
- On A9 01A9, run **Extended diagnostics**, then **Test A9 buttons (15 s)**. Follow the prompts. The report includes the available descriptor and raw HID input bytes. No audio is recorded during the trace.
- **Copy report** and **Save report** use the same English preview. Review the report before sharing it.

fifine headsets and SC sound cards are not supported.

## Install

For Linux, see the [Linux installation guide](README.linux.md).

Download the latest version from **[Releases](https://github.com/Holorigg/fifine-lite/releases/latest)**:

- **`FIFINE-Lite-x.y.z-setup-x64.exe`** – installer. Installs for the current user (no
  administrator rights), adds a Start menu shortcut and an uninstaller, and can turn on
  start with Windows.
- **`FIFINE-Lite-x.y.z-portable-x64.zip`** – portable. Unzip anywhere and run
  `fifine-lite.exe`.

Windows 10 and 11 (64-bit) are supported. Settings are stored in
`%APPDATA%\fifine-lite\settings.json` for both versions.

The files are not code-signed, so Windows SmartScreen may warn about an unknown publisher
on the first run: click **More info → Run anyway**. `SHA256SUMS.txt` in the release lists
the checksums of the files.

### Build from source

1. Install [Rust](https://rustup.rs) (stable, MSVC toolchain).
2. Run `cargo build --release`; the app is `target\release\fifine-lite.exe`.
3. To make the installer and the portable zip as well, install
   [Inno Setup 6](https://jrsoftware.org/isinfo.php) and run `scripts\release.ps1`.
   The files appear in `dist\`.

## Good to know

- On the **AM8 Pro** a custom colour is stored by the microphone itself and stays after
  the app quits. Animations need the app running (the tray is enough).
- On the other models custom colours and animations are streamed from the computer, so the
  app has to keep running for them.
- Select **BM88 Pro → Lighting** to set the boom arm's colour. It keeps its lighting while
  you switch back to your microphone. A few seconds after choosing **Built-in** or quitting
  the app, the arm returns to its built-in effect.
- The voice level meter opens the microphone only while the mixer page is on screen, so
  Studio also opens the selected microphone during recording. The voice-reactive lighting keeps it open
  for as long as it is selected.
- **Updates** – checks GitHub Releases at most once per day (can be disabled in Settings).
  Windows installer/portable and Linux portable verify `SHA256SUMS` and update in place;
  DEB and Arch/CachyOS builds download the verified package and provide the `apt`/`pacman` command.
- The app sends no telemetry or device data over the network; the only network request is the optional GitHub Releases update check.

## How it works

The microphone profiles use the `A5 5A FE …` HID protocol: short commands for
settings, a 256-byte packet for the equalizer, one colour frame per ring update, and a
state report that the app polls a little more than once a second.
The BM88 Pro receives each 36-LED RGB frame in two HID output reports.

What differs between models is described in one place, [`src/profile.rs`](src/profile.rs):
the USB product ID, the number of LEDs, the command code of each setting and where that
setting sits in the state report. The window is laid out from the same description.

| File | Role |
|---|---|
| `src/profile.rs` | Per-model tables |
| `src/protocol.rs` | Packet building and state report parsing |
| `src/device.rs` | The HID thread: discovery, commands, lighting stream, polling |
| `src/diagnostics/` | Built-in Windows/Linux USB+HID diagnostics, privacy filter and report formatter |
| `src/light.rs` | Colour frames and animations |
| `src/eq.rs`, `src/editor.rs` | Equalizer presets, curve and editing rules |
| `src/main.rs`, `ui/app.slint` | The app and its [Slint](https://slint.dev) interface |
| `lang/` | Russian translation |

### Adding a model

Add an entry to `PROFILES` in `src/profile.rs` with the model's product ID, LED count,
command codes and report offsets, and set `verified: false` until someone has run it on
the device. No interface code has to change.

## License

Copyright © 2026 Holorigg. Licensed under the
[GNU General Public License v3.0](LICENSE) (GPL-3.0-only).

You may use, study, change and share the app, including for money. Anything you
distribute that is built on this code must also be released under GPL v3 with its full
source code.

The microphone pictures and the equalizer presets come from fifine Genie and belong to
fifine; they are not covered by the GPL. "fifine" is a trademark of its owner.
