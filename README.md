# Okakii Launcher

The launcher for [Okakii](https://okakii.lol). Press **Play** on a game at okakii.lol and the
launcher installs (or updates) the right client and joins you into the server.

<p align="center"><img src="https://okakii.lol/okakii-brand/okakii-logo.png" width="256" alt="Okakii"></p>

## Download

Grab the latest build from the [Releases](../../releases/latest) page or from
[okakii.lol/download](https://okakii.lol/download).

| Platform | File |
|---|---|
| Windows 10/11 (64-bit) | `OkakiiLauncher.exe` |

### Windows
Run `OkakiiLauncher.exe` once. It installs itself and registers the `okakiiclient://` link, so
**Play** buttons on the site open it. It keeps itself up to date.

## What it does

There are two clients, **2023** and **2026**. Players on either one can join the same server.

1. Reads the game and a one-time sign-in ticket from the `okakiiclient://join?place=…&ticket=…&year=…` link.
2. Downloads the client for that year if it's missing or out of date
   (`/download/OkakiiClient<year>.version`).
3. Starts the client and joins the server.
4. Starts Okakii's anti-cheat next to the client (downloaded from okakii.lol).


## Building

### Windows (`windows/`)
Rust (MSVC toolchain), raw Win32 — a ~2 MB exe with no runtime.
```
cd windows
cargo build --release
```
Output: `windows/target/release/OkakiiLauncher.exe`. `OkakiiLauncher.exe --preview` shows the
window without installing anything (`--preview --done` shows the installed screen).

For a test site, build with `OKAKII_DOMAIN=localho.st` (any 10-character domain).
