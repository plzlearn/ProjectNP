# Project Undying launcher

The player launcher of Project Undying (New World). It logs in to the Project Undying server, prepares
the game copy on Windows and starts the game. How it works is in
[docs/launcher.md](../../docs/launcher.md) and [docs/client-patch.md](../../docs/client-patch.md).

## Authenticator sign-in (0.3.0)

Password logins use `/launcher/v2/login`, `/launcher/v2/register` and `/launcher/v2/second-factor`
(contract: `totp-contract.md` of branch `totp1`), falling back to the old paths on servers
without v2. The QR code is drawn in the launcher from `otpauth_uri`. The secret and the recovery
codes stay in memory only; the token stays in Windows Credential Manager.

## Interface update signing key

Client interface updates are applied only when signed by the key in
`src/client_patch.rs`, `CLIENT_PATCH_PUBLIC_KEY_HEX` (64 hex digits, from
`undying-client-patch public-key`). While it is empty no update is fetched or applied.
Debug builds also take a test key: the first line of `dev-client-patch-key.txt` in the settings
folder (next to `dev-server.txt`). Release builds ignore that file.

The owner's tool is `cargo run --release -p nw-client-patch --features builder --bin
undying-client-patch -- <command>`: `keygen`, `public-key`, `seal` (description, game `assets`
folder, key, bundle out), `diff`, `find` and `loc`. The server serves the bundle named by
`[launcher] client_patch` in the edge config.

## Local test server (debug builds only)

`UNDYING_DEV_API_BASE=http://127.0.0.1:<port>` points a debug build at a local test server.
Release builds ignore it.

## NOTICE

Based on the BlightedEmu launcher (GPL-3.0-or-later):
https://github.com/BlightedEmu/blighted-emu

This launcher is a modified version of `bins/launcher` of that repository and stays under the
same licence, GPL-3.0-or-later (the rest of the repository is AGPL-3.0, see `LICENSE`). The
licence header of each file is kept.

What Project Undying changed:

- Name, colours, logo and icons ("Project Undying"; program `UndyingLauncher`; identifier
  `com.projectundying.launcher`; settings folder `undying-launcher`). The upstream crest and
  backdrop pictures are not used.
- The update check is off: nothing is fetched from the upstream releases and the upstream
  signing key is not trusted (`src/updates.rs`, `UPDATES_ENABLED`).
- The server is built in (`BUILT_IN_SERVER` in `src/server.rs`); the page has no server field.
  Developers can point it at a test server with the environment variable `UNDYING_SERVER` or a
  `dev-server.txt` file (first line: the server domain) in the settings folder; both must name a
  host under `projectundying.com`. News is read only from that domain. The launcher
  never creates that file.
- Sign-up asks for an email address, a user name and a password (typed twice). On Windows the
  login token is kept in Windows Credential Manager ("Project Undying launcher"), not in
  `settings.json`; passwords are never saved.
- The patched game copy is `UndyingNewWorld.exe`; a `BlightedNewWorld.exe` from an older
  launcher is still accepted and renamed at start.
- On Windows the launcher makes the patched game copy itself (`src/prepare.rs`,
  `resources/Undying-Patch.ps1`, a port of the upstream `scripts/patch-client.py`,
  AGPL-3.0-or-later).
