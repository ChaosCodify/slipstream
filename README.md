# Slipstream

[![License: GPL-3.0](https://img.shields.io/github/license/ChaosCodify/slipstream)](LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support%20Me-ff5e5b?logo=ko-fi&logoColor=white)](https://ko-fi.com/chaoscodify)

<img width="1168" height="388" alt="Slipstream — Play games. Max performance. Close the junk" src="docs/brand/banner.png" />

An open-source, telemetry-free alternative to Razer Cortex, for Windows.

Found a bug? [Report it on GitHub](https://github.com/ChaosCodify/slipstream/issues/new).

## Download

Windows 10 or 11, 64-bit.

| File | What it is |
| --- | --- |
| [Slipstream_0.4.2_portable.exe](https://github.com/ChaosCodify/slipstream/releases/download/v0.4.2/Slipstream_0.4.2_portable.exe) | Portable. One file, no install. Put it anywhere and run it. |
| [Slipstream_0.4.2_x64-setup.exe](https://github.com/ChaosCodify/slipstream/releases/download/v0.4.2/Slipstream_0.4.2_x64-setup.exe) | Installer. Adds a Start menu entry. |
| [Slipstream_0.4.2_x64_en-US.msi](https://github.com/ChaosCodify/slipstream/releases/download/v0.4.2/Slipstream_0.4.2_x64_en-US.msi) | MSI package, for managed installs. |

The portable file adds no registry keys and no Start menu entry. It keeps its
settings in `%APPDATA%\dev.local.slipstream`, and the debug log sits next to the
exe.

## TL;DR

Agent Coded Software: You've been warned

You pick games to **Watch**. When a watched game is running, Slipstream maxes
your power plan and closes whatever background junk you told it to close. When
the game closes, it puts everything back.

It never launches the game and never touches the game's process directly — it
only watches from outside. That's on purpose: touching the game process is the
kind of thing that gets flagged by anti-cheat, so this just doesn't do that.

No telemetry, no account. The only network request is the optional update
check: off by default, and it only asks GitHub (`api.github.com`) for the
latest release when you turn it on or click Check now. Go check `main.rs`
and `main.js` yourself if you don't believe me.

Windows only. Fork it, break it, fix it — that's the point.

## Slipstream vs. Razer Cortex

| | Razer Cortex | Slipstream |
|---|---|---|
| Requires account | Yes | No |
| Telemetry | Yes | None — check the source |
| Open source | No | Yes (GPL-3.0) |
| Launches or touches the game process | Yes | No — it only watches |
| Extra bundled apps / bloat | Yes | No |
| Works offline | No | Yes |

## What Slipstream actually touches (handles opened)

Slipstream is deliberately conservative about opening handles to other
processes. Here is the complete list:

- **Watching games**: one Toolhelp32 system snapshot per 5s to read process
  *names* only. No handle is opened to any individual process just to see if it
  is running, and no per-process module (DLL) scan is performed.
- **The game's own process**: a handle is opened **only** when you enable
  "Raise process priority to High" for that game (opt-in, off by default). When
  it fires it does exactly one `OpenProcess(PROCESS_SET_INFORMATION)` +
  `SetPriorityClass(HIGH)` and immediately closes the handle. Nothing else is
  ever read from or written to the game.
- **Blocklisted background apps**: closed with a **single** `taskkill` call per
  boost (all matching images in one invocation), never with PowerShell.
- **System tweaks**: registry values, service start states, the power plan, and
  bcdedit flags — each changed via Windows' own `reg` / `sc` / `powercfg` /
  `bcdedit`, and each change's prior value is written to a journal so it can be
  reverted even if the app crashes mid-boost.

## Low overhead

- Closing the window **destroys** it (WebView2 fully unloads, memory is
  returned) and Slipstream keeps running in the **tray**. Reopen from the tray;
  quit from the tray menu.
- The background watcher is a single thread on a 5s interval and can be set to
  `auto`, `window_open`, or `off` (Settings → Safety).
- Detection is on-demand: it runs when you open the Games tab or hit Rescan —
  not on a timer.

## Screenshots

### Basic — one click

![Basic screen: one Boost bar and the game library](docs/screenshots/01-basic-idle.png)

### Advanced

![Advanced Games tab with the manual boost strip while a boost is running](docs/screenshots/03-advanced-games-boosting.png)

### Settings

![Settings, Look: the six themes and the interface mode row](docs/screenshots/04-settings-look.png)

![Settings, Always close: the blocklist with per-app switches](docs/screenshots/05-settings-blocklist.png)

## Build

You need Node and Rust.

```sh
npm install
npm run tauri dev
npm run tauri build
```

---

## Licence

GPL-3.0 — full text in [LICENSE](LICENSE).

**Not affiliated with Razer.** "Razer Cortex" and "Razer" are trademarks of
Razer Inc. This is an independent, community-built alternative and is in no way
endorsed by or connected to Razer.
