
[![License: GPL-3.0](https://img.shields.io/github/license/ChaosCodify/slipstream)](https://github.com/ChaosCodify/slipstream/blob/main/LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support%20Me-ff5e5b?logo=ko-fi&logoColor=white)](https://ko-fi.com/chaoscodify)

<img width="1168" height="388" alt="Slipstream — Play games. Max performance. Close the junk" src="docs/brand/banner.png" />

[![License: GPL-3.0](https://img.shields.io/github/license/ChaosCodify/slipstream)](LICENSE)
[![Ko-fi](https://img.shields.io/badge/Ko--fi-Support%20Me-ff5e5b?logo=ko-fi&logoColor=white)](https://ko-fi.com/chaoscodify)
## Download

Windows 10 or 11, 64-bit.

| File | What it is |
| --- | --- |
| [Slipstream_0.4.1_portable.exe](https://github.com/ChaosCodify/slipstream/releases/download/v0.4.1/Slipstream_0.4.1_portable.exe) | Portable. One file, no install. Put it anywhere and run it. |
| [Slipstream_0.4.1_x64-setup.exe](https://github.com/ChaosCodify/slipstream/releases/download/v0.4.1/Slipstream_0.4.1_x64-setup.exe) | Installer. Adds a Start menu entry. |
| [Slipstream_0.4.1_x64_en-US.msi](https://github.com/ChaosCodify/slipstream/releases/download/v0.4.1/Slipstream_0.4.1_x64_en-US.msi) | MSI package, for managed installs. |

The portable file adds no registry keys and no Start menu entry. It keeps its settings in `%APPDATA%\dev.local.slipstream`, and the debug log sits next to the exe.

## TL;DR

Agent Coded Software: You've been warned

You pick games to **Watch**. When a watched game is running, Slipstream
maxes your power plan and closes whatever background junk you told it
to close. When the game closes, it puts everything back.

It never launches the game and never touches the game's process
directly — it only watches from outside. That's on purpose: touching
the game process is the kind of thing that gets flagged by anti-cheat,
so this just doesn't do that.

No internet calls anywhere in this thing. Go check `main.rs` yourself
if you don't believe me.

Windows only. Fork it, break it, fix it — that's the point.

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

No internet calls anywhere in this thing. Go check `main.rs` yourself
if you don't believe me.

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

You can tag me in posts with your own screenshots and I'll add some here.

---

## License

GPL-3.0 — full text in [LICENSE](LICENSE).

**Not affiliated with Razer.** "Razer Cortex" and "Razer" are trademarks of
Razer Inc. This is an independent, community-built alternative and is in no
way endorsed by or connected to Razer.

---

# Slipstream — README content blocks

Ready-to-paste blocks for the README / About panel. Grab what you want.



## 1. About description (repo About panel, right side under the repo name)


Open-source, telemetry-free Razer Cortex alternative for Windows. Boosts games without launching or touching the game process.


## 2. Topics (About panel → "Topics")


razer-cortex-alternative game-booster windows tauri foss open-source no-telemetry gaming-performance rust game-launcher


## 3. Tagline / intro paragraph


**Open-source, telemetry-free Razer Cortex alternative for Windows.** A local
"boost & watch" utility: it switches your PC to High Performance while you're
playing a game and closes the background junk (Discord, browsers, overlays)
that steals your frames — then restores your normal power plan when you're
done. No account, no telemetry, no bundled bloat. Built with Tauri (Rust).


## 4. Comparison table

## Slipstream vs. Razer Cortex

|                      | Razer Cortex        | Slipstream                     |
|----------------------|---------------------|--------------------------------|
| Requires account     | Yes                 | No                             |
| Telemetry            | Yes                 | None — check the source        |
| Open source          | No                  | Yes (GPL-3.0)                  |
| Launches or touches the game process | Yes | No — it only watches    |
| Extra bundled apps / bloat | Yes            | No                             |
| Works offline        | No                  | Yes                            |


## 5. Disclaimer (recommended, put somewhere visible)

**Not affiliated with Razer.** "Razer Cortex" and "Razer" are trademarks of
Razer Inc. This is an independent, community-built alternative and is in no
way endorsed by or connected to Razer.





---

Notes:

- Slipstream repo already has the **description** and **topics** above set.
  Edit them anytime in Settings/About if you change your mind.
- The **LICENSE** file (GPL-3.0) is already committed — GitHub auto-detects it
  on the repo page (the badge above renders from it).
- A screenshot sits near the top of the README — it's the single biggest CTR
  lever for a "game booster" search comparison.
