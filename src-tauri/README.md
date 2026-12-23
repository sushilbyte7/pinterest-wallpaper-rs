# src-tauri

Tauri v2 configuration for the app crate in `crates/app` (the crate
points `tauri-build` / `generate_context!` at `tauri.conf.json` here).

- Identifier `app.pinterestwallpaper.rs` and product name carry the RS
  test suffix so test installs never collide with the Python app.
- NSIS per-user install (no admin for the app itself), WebView2
  download bootstrapper for machines without the runtime.
- Updater (Step 9): real minisign pubkey in tauri.conf.json,
  installMode quiet, createUpdaterArtifacts true, NSIS hooks at
  ../installer/hooks.nsh. Endpoint is still an example.invalid
  placeholder until a GitHub repo exists. The private key is
  never in git (docs/UPDATER-KEYS.md).
- Icons copied from the Python app's `assets/` (purple app icon).
  Tauri's full multi-size icon set is generated in Step 9.
