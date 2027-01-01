<div align="center">

<img src="assets/clipzy-icon.png" width="96" alt="">

# clipzy.

Instant replay for Windows. clipzy keeps the last moments of your screen in
memory; press a key and they become an MP4.

[![Release](https://img.shields.io/github/v/release/f1oRi14/clipzy?color=5fbf7f)](https://github.com/f1oRi14/clipzy/releases/latest)
[![Build](https://github.com/f1oRi14/clipzy/actions/workflows/windows.yml/badge.svg?branch=main)](https://github.com/f1oRi14/clipzy/actions/workflows/windows.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

**[Download for Windows](https://github.com/f1oRi14/clipzy/releases/latest)** · [Watch the video](https://youtu.be/UwyT0J2UaYw) · [Leer en español](README.es.md)

[![Buy me a coffee on cafecito.app](https://cdn.cafecito.app/imgs/buttons/button_5.svg)](https://cafecito.app/f1ori14)

![The clipzy window](docs/screenshot.png)

</div>

- Free and open source. No account, ads or telemetry.
- One portable `.exe` that updates itself when you say so.
- NVIDIA, AMD and Intel graphics, integrated or dedicated, and a software
  encoder if there is none.
- 30 seconds to 2 minutes, up to 1080p at 60 FPS.
- PC audio and microphone, each with its own device and volume.
- If the clips folder is full or unplugged, the clip goes to the desktop.

It needs Windows 10 or 11, 64-bit. Windows N also needs the Media Feature Pack.
So far it has been tried on a handful of PCs, mostly with NVIDIA and AMD
graphics. Intel has not been tried yet.

## Use

1. Download `clipzy.exe` from [Releases](https://github.com/f1oRi14/clipzy/releases/latest),
   keep it in a folder where it can stay and open it. Windows may warn that it does not
   know the program, because it is not signed.
2. Wait for `RECORDING`.
3. Press `F8` to save a clip. The key, the folder and everything else can be
   changed in the window.

If a clip has no sound, look at the names next to `AUDIO` and `MICROPHONE`:
they are the devices that clipzy records. Click them to choose others. This
happens when Windows uses one device by default and the game uses another.

The first time, clipzy takes the default devices of Windows. After that only you
change them: plugging in a controller does not. If a chosen device is unplugged,
clipzy records the default one until it is back.

When a clip is saved, a small notification appears over the game, or on another
monitor if the game is in exclusive fullscreen, where Windows shows nothing else.
It is not part of the clips. In the menu, `CLIP ALERT` turns it off, chooses where
it shows or adds a sound, with its own volume. The next clip can record the sound.

clipzy records the main monitor. With more than one, `MONITOR` in the menu shows them as
they are on your desk: click the one to record. While it is not connected, clipzy
records the main one.

Closing the window leaves it in the tray, next
to the clock.

When there is a new version, clipzy opens its window once to tell you, never over a
game. After that, a green arrow in the top-left corner remembers it. Click it to
install it: clipzy downloads it, closes and opens again. To know this, clipzy asks
GitHub for the latest version when it starts and every six hours. It sends nothing
about you or your clips, and installs nothing until you click. `CHECK FOR UPDATES` in the
menu turns this off.

If Windows 11 draws a yellow border around the screen, open the menu in the
top-right corner and choose `REMOVE CAPTURE BORDER` or turn on `FIX YELLOW BORDER`, whichever is there. The
border is never part of the clips.

## Problems

Open the menu in the top-right corner and choose `REPORT A PROBLEM`. GitHub opens with your version of
clipzy and Windows, your graphics card and the last warnings already written; you tell
what happened. Without a GitHub account, `COPY` lets you send it some other way.
clipzy never sends a report by itself.

If clipzy does not open, [open an issue](https://github.com/f1oRi14/clipzy/issues/new/choose).
The complete log is in `%LOCALAPPDATA%\clipzy\logs`. It can contain your Windows user
name and the names of your audio devices.
`clipzy.exe --compatibility-report` writes a report of the hardware to the same folder.

## Build

With [Rust](https://rustup.rs) and the Visual Studio C++ build tools:

```powershell
.\scripts\build.ps1
cargo test -p clipzy -p clipzy-core
.\scripts\package.ps1
```

The last one makes the ZIP. Some tests need a monitor, a graphics card or audio
devices and only run with `-- --ignored --test-threads=1`.

[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how the code is organized, and
[CONTRIBUTING.md](CONTRIBUTING.md) how to help.

## Support

clipzy is free and will stay free. If you like it, you can
[buy me a coffee on Cafecito](https://cafecito.app/f1ori14), a site from
Argentina that charges in Argentine pesos.

## Privacy

No accounts, ads or telemetry, and your clips never leave your PC. clipzy only connects to
GitHub, to look for new versions. [PRIVACY.md](PRIVACY.md) has the details.

## Code signing policy

clipzy is not signed yet. It plans to use the free code signing for open source projects of
[SignPath.io](https://about.signpath.io), with a certificate by
[SignPath Foundation](https://signpath.org).

- Versions after 1.2.9 are built by [GitHub Actions](.github/workflows/release.yml) from
  the code in this repository.
- Author, reviewer and approver: [fiori](https://github.com/f1oRi14), who reviews the
  changes of other people and approves each version by hand.
- Privacy policy: [PRIVACY.md](PRIVACY.md).

## License

The code of clipzy is [MIT](LICENSE). The window uses [Slint](https://slint.dev) under the
[GPL-3.0](THIRD_PARTY_LICENSES/GPL-3.0.txt), so `clipzy.exe`, which contains it, is
distributed under the GPL-3.0. The other libraries and the fonts are listed in
[THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt).
