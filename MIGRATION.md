# Migration plan: Python app → Pinterest Wallpaper RS

> **Status: PLAN ONLY — NOT EXECUTED.** Nothing in this document
> has been done. The Python app keeps running exactly as before;
> the RS build uses `-RS` names and its own folder so both coexist.
> Every step below needs the owner's explicit go-ahead first, in
> order, and Python cleanup happens only after the RS tray is
> verified on the real PC. There is no automatic migration.

## Why this is low-risk

Both apps read/write the same data contract (`config.json`,
`data/*.json`, `data/queue/`, `Favorites/` — plan section 1.9), so
migration is "copy the folder contents, verify, then decide".
Copy, never move: the Python folder stays intact as the fallback
until the owner deletes it by hand.

## Gates (ask-first, in order)

### Gate 0 — prerequisites (owner approval each)

- [ ] GitHub repo created (outward step; not done yet) and first
      Windows CI build green, or a local Windows build produced.
- [ ] Installer verified on the PC per `installer/README.md`
      checklist (fresh install, UAC decline, update, uninstall
      keeps data) with a throwaway `-RS` install.
- [ ] Pre-logon verified on the PC (shutdown → sign-in screen →
      new wallpaper already there; quick restart keeps it;
      Fast Startup on/off).
- [ ] Owner says: start migration.

### Gate 1 — copy data (Python still running)

- [ ] Pause/keep the current wallpaper in the Python app if a
      change mid-copy would be confusing (optional).
- [ ] Copy (do not move) from the Python install folder into the
      RS install folder (`%LOCALAPPDATA%\PinterestWallpaper-RS`):
      `config.json`, `data\` (queue images + all JSON), and
      `Favorites\`. Overwrite only the blank seeded RS config.
- [ ] Compare: queue count, Favorites count, `config.json` feed
      set — RS `--status` output matches the Python app's status
      on the same data; `--self-check` exits 0.
- [ ] Feed/curation unchanged: same manifest URL, same feedback
      endpoint; keywords in config carry over as-is.

### Gate 2 — verify RS tray for one full day cycle

- [ ] RS tray icon/menu/tooltip correct; every menu item tried
      once (Change Now, Like, Keep, Resume, Not For Me, Open Pin,
      Favorites, Settings, Check for Updates).
- [ ] App window identical behaviour; close window → WebView2
      processes gone in Task Manager, tray RAM small; reopen works.
- [ ] Startup change respects the 6-hour interval; refill tops
      the queue back to 15; Like/Not-For-Me feedback actually
      arrives at the feedback endpoint.
- [ ] One real shutdown/startup cycle with pre-logon ON.
- [ ] Owner confirms: RS is the daily driver. Until then both
      apps coexist; if anything disappoints, exit the RS tray,
      run RS `--unregister-tasks`, and Python is exactly as before.

### Gate 3 — Python cleanup (only after Gate 2, explicit approval)

Only with the owner's explicit go-ahead naming this step:

- [ ] Remove Python scheduled tasks `PinterestWallpaper-Apply`,
      `PinterestWallpaper-Refill`, `PinterestWallpaper-PreApply`
      (and legacy `PinterestWallpaper-Tray` if present) and the
      `Pinterest Wallpaper Tray` Startup shortcut. These names are
      listed in code as `python_cleanup_candidates(explicit_opt_in)`
      in `crates/core/src/tasks.rs` — a pure list, deliberately not
      wired to any CLI mode; cleanup is done manually/verified,
      never by a default RS path.
- [ ] One UAC prompt for the SYSTEM task; declining leaves it —
      verify in Task Scheduler and report plainly.
- [ ] Python folder itself: left untouched as fallback. Deleting
      it is the owner's manual decision, later, never scripted.
- [ ] Decide `-RS` naming: keep (harmless) or rename to the final
      names in `crates/core/src/names.rs` + tauri.conf.json in a
      dedicated release (tasks/shortcut re-registered, old `-RS`
      entries removed with approval). Not part of first migration.

## Rollback at any gate

Exit RS tray → RS `--unregister-tasks` (removes only `-RS`
entries) → Python tasks/shortcut/folder were never touched before
Gate 3, so the Python app resumes exactly as before. After Gate 3,
rollback = re-run the Python installer; its data folder was kept.
