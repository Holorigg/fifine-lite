# FIFINE Lite for Linux

The Linux build targets x86-64 desktops. It works with X11 or Wayland and uses the same device profiles as the Windows app. Physical USB testing on Linux is still pending.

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

## Standard AM8 on Fedora, Arch and CachyOS

For 3142:A010, install the **current** rule even if audio and the mute button already work. Check for an older file in /etc/udev/rules.d that overrides the package copy. The new rule also grants the active desktop user access to the AM8 USB device. USB permissions apply to the entire device. Lite claims only interface 4 and never detaches a kernel driver.

If MI_03 is Consumer Control and MI_04 is an unbound HID interface with zero endpoints, Lite can use direct USB control transfers through usbfs. It checks the AM8 report descriptor before requesting B5. An accessible hidraw node for the buttons alone cannot carry these requests.

After reconnecting, select AM8, choose **Retry connection**, then **Extended diagnostics**. Check MI_04 endpoint count, USB user read/write access, the open/claim/descriptor result and B5. A busy interface can indicate another control application is running. Please include the report and whether the LEDs visibly changed. This path still needs testing on physical Linux hardware.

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

Пакет .deb рассчитан на Ubuntu 24.04 x86-64. Установите `.deb` командой выше, переподключите устройство и запустите FIFINE Lite из меню приложений. Для portable-архива правило udev нужно установить один раз вручную. Саму программу запускайте от обычного пользователя. Если устройство не подключается, откройте **Настройки → Diagnostics** (или кнопку **Diagnostics** в баннере), чтобы проверить `sysfs`, права `hidraw` и перекрытие правил в `/etc/udev/rules.d` и `/usr/lib/udev/rules.d`.

Трей работает в окружениях с поддержкой StatusNotifierItem, например KDE Plasma. Если трея нет, закрытие окна завершает программу. Настройки сохраняются в `$XDG_CONFIG_HOME/fifine-lite/settings.json` или `~/.config/fifine-lite/settings.json`. Для индикатора уровня и голосовой подсветки нужен аудиовход FIFINE, доступный через PipeWire (PulseAudio), PulseAudio или ALSA.

Для AM8 3142:A010 обновите правило udev даже при рабочем звуке. Если на MI_04 нет узла hidraw, программа проверит прямой USB-доступ. Правило даёт активному пользователю доступ к USB-устройству целиком. Lite запрашивает только интерфейс 4 и не отсоединяет системные драйверы. После переподключения нажмите **Retry connection** и запустите **Extended diagnostics**.
