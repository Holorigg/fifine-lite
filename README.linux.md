# FIFINE Lite for Linux

The Linux build is compiled on Ubuntu 24.04 for x86-64. It works with X11 or Wayland and uses the same device profiles as the Windows app. Physical USB testing on Linux is still pending.

## Install

On Arch Linux or CachyOS, download the x86_64 package and run

```sh
sudo pacman -U ./fifine-lite-*-x86_64.pkg.tar.zst
```

On Ubuntu 24.04, install the `.deb` from the directory where you downloaded it:

```sh
sudo apt install ./FIFINE-Lite-*-linux-x64.deb
```

Reconnect the FIFINE USB device and open **FIFINE Lite** from your application menu. The package installs the app, launcher and HID permission rule.

To run the portable archive, extract it, open a terminal in the extracted folder and install its HID rule once:

```sh
sudo install -m 644 70-fifine-lite.rules /etc/udev/rules.d/70-fifine-lite.rules
sudo udevadm control --reload-rules
# Reconnect the USB device, then:
./fifine-lite
```

Run FIFINE Lite as your regular user. The rule grants HID access to the active desktop user for the FIFINE models listed in the app.

If the device still does not connect, open **Settings → Diagnostics** (or click **Diagnostics** on the connection banner) to inspect `sysfs` USB/HID detection, `hidraw` permissions, and whether a manual `/etc/udev/rules.d/70-fifine-lite.rules` file overrides the packaged `/usr/lib/udev/rules.d/70-fifine-lite.rules` rule.

## Desktop behaviour

- The tray works in desktops with a StatusNotifierItem host, such as KDE Plasma. If your desktop has no tray host, closing the window quits the app. **Start at login** opens a window in that case.
- Settings are stored in `$XDG_CONFIG_HOME/fifine-lite/settings.json` or `~/.config/fifine-lite/settings.json`.
- Built-in updates check GitHub Releases (optional, toggleable in Settings) and verify `SHA256SUMS-LINUX.txt`: portable installs update the binary in place; DEB and Arch/CachyOS installs download the verified package into `~/Downloads` and provide the `apt`/`pacman` command without modifying `/usr/bin/fifine-lite`.
- The level meter and voice-reactive lighting use PipeWire's PulseAudio compatibility service, PulseAudio, or ALSA through CPAL. A recognized FIFINE audio input must be available.

## Build from source

On Ubuntu 24.04, install Rust with rustup and the native build dependencies:

```sh
sudo apt install build-essential pkg-config libasound2-dev libpulse-dev libudev-dev libfontconfig-dev
cargo build --release --locked
./target/release/fifine-lite
```

The release binary also uses the usual X11 or Wayland desktop libraries. For testing on a minimal system, `SLINT_BACKEND=winit-software` selects Slint's software renderer.

## По-русски

На Arch Linux и CachyOS установите пакет командой `sudo pacman -U ./fifine-lite-*-x86_64.pkg.tar.zst`. Правило udev входит в пакет. После установки переподключите микрофон.

Версия для Linux собрана на Ubuntu 24.04 для x86-64. Установите `.deb` командой выше, переподключите устройство и запустите FIFINE Lite из меню приложений. Для portable-архива правило udev нужно установить один раз вручную. Саму программу запускайте от обычного пользователя. Если устройство не подключается, откройте **Настройки → Diagnostics** (или кнопку **Diagnostics** в баннере), чтобы проверить `sysfs`, права `hidraw` и перекрытие правил в `/etc/udev/rules.d` и `/usr/lib/udev/rules.d`.

Трей работает в окружениях с поддержкой StatusNotifierItem, например KDE Plasma. Если трея нет, закрытие окна завершает программу. Настройки сохраняются в `$XDG_CONFIG_HOME/fifine-lite/settings.json` или `~/.config/fifine-lite/settings.json`. Для индикатора уровня и голосовой подсветки нужен аудиовход FIFINE, доступный через PipeWire (PulseAudio), PulseAudio или ALSA.
