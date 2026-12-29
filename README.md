# Pinterest Wallpaper RS

Rust / Tauri v2 rewrite of Pinterest Wallpaper: a Windows tray app
that changes your desktop wallpaper **only at startup/logon** —
never while the PC is on — from a curated feed you supply, with a
local queue of 15, day/night brightness matching, a pre-logon
(SYSTEM boot task) change so the new wallpaper is already there at
sign-in, and Like / Keep / Not For Me taste feedback.

Version **0.2.4**. Test builds use `-RS`-suffixed names (scheduled
tasks, Startup shortcut, install folder, bundle id) so they run
side by side with the Python app without colliding. See
`crates/core/src/names.rs`.

> **Status: Steps 0–10 prepared; not yet released.** Core logic
> (config/data, feed/refill, apply/feedback, CLI, tray/window
> state, task registration, pre-logon decision logic, installer
> file contract, update orchestration) is unit-tested on Linux.
> The Windows parts (tray, WebView window, registry hive pre-logon,
> NSIS installer, updater plugin) are type-checked for the Windows
> target where possible and **untested-needs-Windows**: no
> installer has been built, no GitHub repo/release exists yet, and
> migration from the Python app has **not** been executed
> (plan only: `MIGRATION.md`). The Python app is untouched.

## Bring your own feed

This app ships with **no feed, no keys and no account**. It never
fetches Pinterest and needs no Pinterest login. Copy
`config.example.json` to `config.json` (the installer seeds a
blank one on first install) and set:

- `feed_url` — HTTPS URL of your own `manifest.json`:

  ```json
  {
    "items": [
      {
        "id": "wallpaper-1",
        "image_url": "https://example.com/images/wallpaper-1.jpg",
        "pin_url": "https://example.com/original/wallpaper-1",
        "category": "anime",
        "luminance": 0.31,
        "width": 1920,
        "height": 1080
      }
    ]
  }
  ```

- `feedback_url` / `feedback_key` — optional endpoint that
  receives Like / Not For Me feedback (wallpaper id, category,
  tags, pin URL, verdict, timestamp). Leave blank to queue
  feedback locally only.

With a blank config the app is a safe no-op and the local queue
still works. Other settings (minimum change interval, day/night
hours, taste keywords, queue size) are in the app window and in
`config.json`.

## How it behaves

- Automatic change only at startup/logon, at most once per
  `min_change_interval_hours` (default 6). Quick restarts keep the
  same wallpaper and consume nothing.
- Queue of 15 wallpapers downloaded ahead of time; refill 2 min
  after logon then every 4 hours, and in the background when the
  queue runs low. Change Now on an empty queue fetches one fresh
  wallpaper first. Offline with an empty queue: current wallpaper
  is left untouched.
- Light wallpapers by day, dark at night (configurable hours;
  brightness never blocks a change).
- **Like** = feedback only. **Keep** = save to `Favorites\` +
  pause rotation. **Not For Me** = block forever + replace now.
- **Previous** = bring back the wallpaper that was just replaced
  (press again to toggle back). Clicking any queued thumbnail
  sets that wallpaper immediately.
- Closing the app window destroys its WebView; the tray keeps
  running small. Exit from the tray stops only the tray —
  scheduled apply/refill keep running. No desktop shortcuts, ever.

## Install

No public release exists yet. When one does, install is a per-user
NSIS installer (no admin needed for the app itself; one UAC prompt
for the optional SYSTEM pre-logon task — declining leaves pre-logon
OFF and the wallpaper changes just after logon instead):

```bat
"Pinterest Wallpaper RS_0.2.4_x64-setup.exe" /S
```

`/S` is the silent switch; without it you get the normal installer
UI. The installer registers the `-RS` tasks + Startup tray
shortcut, preloads the queue, launches the tray and verifies it,
logging `SUCCESS`/`FAILURE` to `data\install.log`. WebView2 is
downloaded by bootstrapper on machines without it. Details:
`installer/README.md`.

### SmartScreen

The installer is **not code-signed** (signing certificates cost
money yearly), so Windows SmartScreen will show "Windows protected
your PC / unknown publisher" on first download. Click **More info
→ Run anyway** once if you trust the source. This is separate from
update signing: in-app updates are minisign-signed and verified
against the public key in `src-tauri/tauri.conf.json` before
anything installs (`docs/UPDATER-KEYS.md`).

## Update

In-app, via the official Tauri updater: check at startup then at
most daily, one notification per version, **Later** snoozes that
version forever. **Update Now** downloads the signed installer,
verifies its signature, snapshots config/state/task registrations
to `data\update-backup\`, caches the installer for rollback, and
installs quietly (`/S /UPDATE /R`), relaunching the tray. Your
`config.json`, `data\` and `Favorites\` are never overwritten.
Any failure (offline, bad signature, installer error) shows a
tray notification + app banner with the reason and
`data\update.log`, leaves the current version running, and offers
**Roll Back** to the cached previous version when one exists.
Until a release endpoint is configured, update actions honestly
report "not configured in this build yet".

## Uninstall

Windows Settings → Apps, or `uninstall.exe /S` in the install
folder. Removes only the `-RS` scheduled tasks, Startup shortcut,
exe and registry entries (one UAC prompt for the SYSTEM task;
declining warns that it may still exist). **Kept, always:**
`config.json`, `data\` (queue, history, feedback) and
`Favorites\` — delete the install folder by hand if you want them
gone.

## Privacy

No telemetry, no account, no Pinterest access. Network traffic is
only: your `feed_url` manifest + its images, your optional
`feedback_url`, and the update endpoint. The public tree is
privacy-scrubbed (blank feed/feedback placeholders, no personal
paths/keys) and gated by `scripts/privacy-grep.sh` in CI.

## CLI modes

Same exe, headless: `--apply [--force]`, `--refill [--limit N]`,
`--dry-run`, `--like`, `--keep`, `--resume`, `--not-for-me`,
`--open-pin`, `--status`, `--self-check`, `--check-update`,
`--rollback-update`, `--register-tasks`, `--unregister-tasks`,
`--preapply …` (SYSTEM boot task), `--verbose`, `--help`.
Logon/boot modes always exit 0; update stages have distinct exit
codes (see `installer/README.md`).

## Build

Core + Windows-stub crates (any OS):

```sh
cargo test            # default-members: wallpaper-core + wallpaper-win
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
bash scripts/privacy-grep.sh
```

The Tauri app crate (`crates/app`) is excluded from default
members: on Linux it needs GTK/WebKitGTK system libraries. The
supported route is Windows — GitHub Actions `windows-latest`
(`.github/workflows/`, prepared, not yet verified) or a Windows PC
with Rust + MSVC build tools. From Linux, the app crate is
type-checked for the Windows target with
`scripts/appcheck-windows.sh` (needs `llvm-rc` on PATH; reqwest +
the updater plugin adapter are stubbed in that harness copy only,
because their C dependencies need MSVC headers).

## Layout

- `crates/core` — platform-independent logic (config, data, queue,
  feed, apply, feedback, tasks, pre-logon decisions, installer
  contract, update orchestration)
- `crates/win` — Windows integration (`cfg(windows)`, stub elsewhere)
- `crates/app` — Tauri binary: tray + window + headless CLI modes
- `src-tauri/` — Tauri config, capabilities, icons
- `installer/` — NSIS hooks + installer/updater docs
- `ui/` — static UI (no build step)
- `docs/` — updater key custody; `MIGRATION.md` — Python → RS
  migration plan (not executed)

Created with ❤ by Sushil
