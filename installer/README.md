# Installer / uninstaller / updater (Step 9)

**Status: prepared, untested-needs-Windows.** No installer has been
built yet (that needs a Windows machine or the GitHub Actions
`windows-latest` runner, and no GitHub repo exists yet). The file
contract and update orchestration are unit-tested on Linux
(`crates/core/src/installer.rs`, `crates/core/src/update_install.rs`,
`crates/core/tests/installer_hooks.rs`); the NSIS hooks themselves
verify on Windows.

## Installer (NSIS, per-user)

Configured in `src-tauri/tauri.conf.json`:

- `bundle.targets: ["nsis"]`, `createUpdaterArtifacts: true`
  (signed `.sig` next to the setup exe for the updater)
- `bundle.windows.nsis.installMode: "currentUser"` — installs to
  `%LOCALAPPDATA%\PinterestWallpaper-RS`, no admin needed for the
  app itself, quiet updates possible
- `bundle.windows.webviewInstallMode: downloadBootstrapper` —
  fetches WebView2 on machines without it
- `bundle.windows.nsis.installerHooks: ../installer/hooks.nsh`
- `config.example.json` bundled as a resource next to the exe
- Silent install: `Pinterest Wallpaper RS_0.2.0_x64-setup.exe /S`

`hooks.nsh` POSTINSTALL, in order: seed blank `config.json` from
`config.example.json` **only if absent** (existing config never
overwritten), delete any desktop shortcut (none ever), run
`exe --register-tasks` (Apply/Refill `-RS` tasks + Startup tray
shortcut + SYSTEM pre-logon task; **one UAC prompt**, declining
leaves pre-logon OFF with a clear message and logon apply as
fallback), run `exe --self-check`, then on fresh install preload
`exe --refill --limit 15` (blank feed = safe no-op), launch the
tray and verify its process via `tasklist`. Every stage logs to
`data\install.log` and ends in an explicit `SUCCESS:` / `FAILURE:`
line with the log paths — never a silent "Done", never a prompt or
keypress wait of our own.

On quiet update (`/S /UPDATE /R` from the updater plugin) the hook
re-registers tasks + self-checks, skips preload/second launch, and
the template relaunches the tray, which verifies the pending
update (version + self-check) and notifies SUCCESS or FAILURE with
a rollback offer.

## Uninstaller

True uninstall (gated in PREUNINSTALL against update/reinstall,
where the hook also runs): `exe --unregister-tasks` removes only
the `-RS` tasks + Startup shortcut (one UAC prompt for the SYSTEM
task; declining prints a WARNING that the pre-logon task may still
exist and how to remove it). The NSIS uninstaller then removes the
exe/uninstaller/registry/shortcuts it owns.

**Kept, always:** `config.json`, `data\` (queue, history,
feedback, logs, update backup) and `Favorites\`. Delete the
install folder by hand if you want them gone. The Python app's
tasks/shortcut/folder are never touched (`-RS` isolation).

Silent uninstall: `uninstall.exe /S` (in the install folder).

## Updater (official tauri-plugin-updater)

- `plugins.updater.pubkey` = real minisign public key (Step 9,
  generated outside the repo; see `docs/UPDATER-KEYS.md`)
- `plugins.updater.windows.installMode: "quiet"` → NSIS
  `/S /UPDATE /R`, no interaction
- `plugins.updater.endpoints` = `example.invalid` placeholder
  until a GitHub repo exists (gate: no repo creation yet); update
  actions report "not configured" honestly meanwhile
- Check/snooze: daily throttle + per-version snooze
  (`core::update_check`); a snoozed version is never downloaded
- Before install: snapshot `config.json` + `data/state.json` +
  task XML + preserved-file hashes to `data/update-backup/`,
  cache the verified installer there for future rollback, write a
  pending marker, log every stage to `data/update.log`
- Signature mismatch / failed download / installer failure:
  abort, current version untouched, tray notification + app banner
  "Update failed: … Log: data\update.log", rollback offer from
  the cached previous installer when one exists
- Exit codes per stage: check 10, download 11, signature 12,
  snapshot 13, install 14, register 15, restart 16, self-check 17,
  rollback 18 (`--check-update`, `--rollback-update`,
  `--self-check` CLI modes honour them)
- Every child process: stdin closed, hard timeout with kill, exit
  code checked (`core::child`) — the Python `pause` hang class is
  regression-tested, including a hung installer simulation

## Verify on Windows (Step 9 checklist)

1. Fresh install (interactive + `/S`): SUCCESS line in
   `data\install.log`, tray icon + purple taskbar icon, tasks
   `PinterestWallpaper-RS-*` in Task Scheduler, Startup shortcut
   `-RS`, **no desktop shortcut**, blank `config.json` created.
2. UAC decline at install: pre-logon OFF message, logon apply
   still works.
3. Update vA → vB (local test release): quiet, tray back, version
   shown, config/queue/Favorites byte-for-byte, tasks intact.
4. Failed update (bad signature / offline): error banner +
   notification, old version running, `data\update.log` complete.
5. Uninstall (interactive + `/S`): `-RS` tasks/shortcut gone,
   config/data/Favorites kept, Python app untouched.
