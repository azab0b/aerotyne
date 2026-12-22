<div align="center">

<img src="assets/aerotyne.svg" width="96" alt="">

# Aerotyne

**AirPods on Linux, done properly.** Opens instantly, uses AAC, and lets you decide when your AirPods connect.

<img src="docs/images/pro3.png" width="860" alt="Aerotyne showing AirPods Pro 3 with batteries, listening modes and heart rate">

</div>

## Features

- **One card per pair**, each with its own Connect and Disconnect button.
- **AAC by default.** Aerotyne picks AAC whenever your AirPods connect. You can switch codec by hand too.
- **You control automatic connection.** Turn it off for a pair, and it connects only when you press Connect.
- **Charge guard.** AirPods Max that charge from empty can connect and drop over and over. Aerotyne notices, holds them off until they reach a level you choose, then lets them back.
- **Heart rate** from AirPods Pro 3, live in the window or in a terminal. It is never logged or saved. A setting puts it in your taskbar while it is being measured.
- **Game mode** asks your AirPods for a smaller sound buffer, so sound lags less behind the picture. AirPods Max went from 150 ms to about 60 ms. The setting shows the delay they report.
- **Listening modes:** noise cancelling, transparency, adaptive and off, from the window, the tray, a terminal or a keyboard shortcut.
- **Battery** for each bud and the case, in the window, tray and popup, and shared with your desktop.
- **Ear detection:** pauses when you take them off and resumes when you put them back.
- **Corner popup** when a pair connects, is nearby, or runs low.
- **Device settings:** conversation awareness, personalised volume, press speed, volume swipe, microphone side, Digital Crown direction, rename and more. Only what your model supports is shown.

<p align="center">
<img src="docs/images/max.png" width="640" alt="AirPods Max on hold while charging from empty">
<br>
<img src="docs/images/popups.png" width="860" alt="Popups for connected, nearby and on hold">
</p>

## Install

You need BlueZ, PipeWire (with `pipewire-pulse`) or PulseAudio, and a recent stable Rust (1.92 or newer).

**Arch, CachyOS and friends**

```sh
git clone https://github.com/azab0b/aerotyne
cd aerotyne/packaging
makepkg -si
```

**Any distribution, for your user only**

```sh
git clone https://github.com/azab0b/aerotyne
cd aerotyne
./packaging/install.sh              # installs into ~/.local
./packaging/install.sh --uninstall  # removes it, keeps your settings
```

On Debian and Ubuntu, building needs `pkg-config libdbus-1-dev libfontconfig-dev libpulse-dev libwayland-dev libxkbcommon-dev`.

Pair your AirPods once in your system's Bluetooth settings, then open Aerotyne. Turn on **Start at login** in its settings to keep it in the tray.

Quit LibrePods and similar apps first: two programs steering the same AirPods undo each other's work.

## Command line

```sh
aerotyne                       # open the window
aerotyne status                # battery, mode and codec (--json for scripts)
aerotyne connect max           # part of the name is enough
aerotyne connect max --anyway  # even while charge guard holds them
aerotyne mode cycle            # or off, anc, transparency, adaptive
aerotyne heart-rate watch      # AirPods Pro 3
aerotyne doctor                # looks for common problems, changes nothing
aerotyne --demo                # try it with simulated AirPods
```

On KDE Plasma you can bind the listening modes, connect and disconnect to keys under System Settings, Keyboard, Shortcuts.

## Speed

Release build on a 16-thread desktop, using simulated AirPods in a virtual KWin session:

| | |
|---|---|
| Start to first painted window | about 25 ms |
| Open again from the tray | about 6 ms |
| CPU while hidden | about 0.01% |
| Memory while hidden | about 35 MB |

## Good to know

- **Two pairs at once:** Linux lets only one connected pair use AAC. When you put on a pair and another one lies connected but unused, Aerotyne disconnects the unused one so that yours gets AAC. A pair you are wearing is left alone.
- **Heart rate** takes several seconds to settle after you put the buds in. If another app used the connection first, disconnect and connect once.
- **Game mode** works fully from the next time playback starts after a pause of a few seconds. After you turn it off, reconnect to get the normal buffer back.
- **Blocked devices:** charge guard and "Connect automatically: off" work by blocking the pair in BlueZ. Aerotyne lifts its blocks when it quits. If you ever find a pair blocked, press Connect or run `aerotyne doctor`.
- **The popup** needs a compositor with layer-shell, such as KDE Plasma, Hyprland or Sway. Elsewhere you get a normal notification.
- **Settings** are in `~/.config/aerotyne/config.toml`.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo run -p aerotyne-app -- --demo
```

| Crate | What it does |
|---|---|
| `model` | Shared types: devices, settings, commands, state |
| `proto` | The AirPods protocol, as pure parsing and encoding |
| `bt` | BlueZ over D-Bus, and the connection to the AirPods |
| `audio` | Codecs, volume and output, and media players |
| `engine` | All decisions: charge guard, connecting, ear detection |
| `ui`, `popup` | The window and the corner popup, made with [Slint](https://slint.dev) |
| `app` | The program: tray, command line, autostart |

Protocol notes are in [docs/protocol](docs/protocol).

## Credits

Aerotyne started as a rewrite of [LibrePods](https://github.com/kavishdevar/librepods) by Kavish Devar and contributors. Their reverse engineering of the AirPods protocol made it possible. The protocol notes and the AirPods pictures come from that project. Heart rate support builds on work shared in [omarchy-pods](https://github.com/thisisgm/omarchy-pods) and LibrePods forks.

Fonts: [Bricolage Grotesque](https://github.com/ateliertriay/bricolage) and [Instrument Sans](https://github.com/Instrument/instrument-sans), both under the SIL Open Font License.

## License

[GPL-3.0-or-later](LICENSE), like LibrePods.

Not affiliated with Apple. AirPods is a trademark of Apple Inc.
