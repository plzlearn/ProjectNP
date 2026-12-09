# The Project Undying launcher: install, game preparation, updates and releases

The player launcher is `bins/launcher`. Its window is a web page (`bins/launcher/ui`) in a Tauri
shell. The Rust part logs in, starts the game and reads the news. The page only shows what Rust
sends and calls Rust for each button. How the launcher starts the patched game is in
[client-patch.md](client-patch.md).

This launcher is based on the BlightedEmu launcher (GPL-3.0-or-later),
https://github.com/BlightedEmu/blighted-emu. See `bins/launcher/README.md`.

## Install

| System | File | What to do |
|---|---|---|
| Windows | `UndyingLauncher_<version>_x64-setup.exe` | Run it once. It installs for the current user only (no admin prompt). Windows 10 and 11 already have the web view it needs. |
| Linux | `UndyingLauncher_<version>_amd64.AppImage` | Make it executable (`chmod +x`) and run it. |

The setup file has no paid code-signing certificate, so on the first install Windows shows
"Windows protected your PC". Click "More info", then "Run anyway".

The launcher keeps its settings in a folder of its own
(`<user config folder>/undying-launcher/settings.json`). It never reads or writes the settings of
the upstream BlightedEmu launcher (`blighted-launcher`).

The launcher connects to one server, `central.projectundying.com` (`BUILT_IN_SERVER` in
`bins/launcher/src/server.rs`). Players never type a server.

### A test server (developers)

A developer points the launcher at a test server with the environment variable `UNDYING_SERVER`,
or with a file `dev-server.txt` in the settings folder whose first line names the server. The
value is a domain with an optional port, for example `test.projectundying.com:8443`. A release
build takes only a server under `projectundying.com`, so a planted file cannot send a player's
launcher to another server. A debug build takes any server, for a local test world:

```powershell
cd bins\launcher; cargo tauri build --debug --no-bundle
$env:UNDYING_SERVER = "undying.test:8443"; ..\..\target\debug\UndyingLauncher.exe
```

The launcher checks the server's certificate against the trust store of the system. A test world
with a certificate of its own certificate authority needs that authority in the Windows store
(Current User, Trusted Root Certification Authorities), and `login.<domain>` and `game.<domain>`
must resolve to the server, for example with lines in the Windows hosts file.

## Game preparation (Windows)

The game runs from a patched copy of the game program, `BlightedNewWorld.exe`, next to the
official `NewWorld.exe` ([client-patch.md](client-patch.md)). On Windows the launcher makes this
copy itself (`bins/launcher/src/prepare.rs`):

- When the launcher starts and the Game option does not point at an existing
  `BlightedNewWorld.exe`, it prepares the game by itself. "Prepare game" in Options does the same
  at any time.
- It runs the built-in script `bins/launcher/resources/Undying-Patch.ps1` with Windows PowerShell
  (`-NoProfile -ExecutionPolicy Bypass -File <temporary file>`, no console window). The script
  finds New World in the Steam libraries, or takes the folder of the Game option when
  `NewWorld.exe` is in it.
- The left column shows the steps "Found New World on Steam", "Preparing your copy" and "Ready".
  If the script fails, its error text shows there, with "Try again".
- Play stays off until the patched copy exists. The script only reads `NewWorld.exe`; it writes
  `NewWorld.exe.orig` (once) and `BlightedNewWorld.exe`.

On Linux the launcher does not prepare the game; make the copy with `scripts/patch-client.py`.

## Updates

This launcher does not check for updates yet. It never reads the releases of the upstream
repository and does not trust the upstream signing key: `bins/launcher/tauri.conf.json` has no
`plugins.updater` block, `bundle.createUpdaterArtifacts` is `false`, the updater plugin is not
registered (`bins/launcher/src/main.rs`), and the page shows no update state.

TODO: to turn updates on with our own endpoint and key, follow the note at `UPDATES_ENABLED` in
`bins/launcher/src/updates.rs`. The update code and the pop-up of the upstream launcher are kept
for that day. Until then, players install a new setup file by hand.

## Making a release

The upstream release workflow (`.github/workflows/launcher-release.yml`) is kept, with the file
names of this launcher, but it does not work as it is: it expects update signatures (`.sig`
files) and a signing key, which this launcher does not have while updates are off. Do not run it
before the update TODO above is done. Until then, build the setup file on a PC (below).

## Building on this PC

The build needs the Tauri command (`cargo install tauri-cli --version 2.12.4 --locked`). The
Linux build also needs WebKitGTK 4.1 (`libwebkit2gtk-4.1-dev`).

```bash
cd bins/launcher && cargo tauri build --no-bundle
```

That makes the plain program with the page built in (`target/release/UndyingLauncher`, on Windows
`target\release\UndyingLauncher.exe`). The Windows setup file and the AppImage are made with:

```bash
cd bins/launcher && cargo tauri build --bundles nsis
cd bins/launcher && cargo tauri build --bundles appimage
```

The app icons (`bins/launcher/icons`) are drawn from the Project Undying mark by
`bins/launcher/resources/make-icons.ps1` (Windows PowerShell and System.Drawing only).
