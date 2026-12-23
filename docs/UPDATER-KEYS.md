# Updater signing keys (Step 9)

The Tauri updater only installs artifacts signed with the
minisign (Ed25519) keypair whose **public** key is in
`src-tauri/tauri.conf.json` (`plugins.updater.pubkey`). This
cannot be disabled, and it is separate from Windows code signing
(SmartScreen): the installer itself is unsigned.

## Where the keys are

- Public key: in `tauri.conf.json` (committed, safe to share) and
  in `~/workspace/pinterest-wallpaper-rs-keys/updater.key.pub`
  on the dev VM (outside this repo).
- **Private key: `~/workspace/pinterest-wallpaper-rs-keys/updater.key`
  on the dev VM, outside this repo, mode 600. Never commit it,
  never print it, never paste it into chat/logs/issues.**
  Anyone holding it can sign updates every installed copy will
  trust. If it is lost, existing installs can never verify a
  future update (users would reinstall manually once).
- The key was generated passwordless (`rsign generate -E -W`,
  minisign-compatible Ed25519; Tauri CLI was not available on the
  dev VM) and converted to Tauri's file format (base64 of the
  minisign key file). Sign/verify + tamper-failure were
  round-trip tested at generation; signing a real release
  artifact with the Tauri bundler is still **unverified** until
  the first Windows CI build.
- Backup instructions live next to the key
  (`BACKUP-INSTRUCTIONS.md` in the keys folder): keep two offline
  copies, then set the GitHub Actions secret (below) when the
  repo is created.

## Release signing (when the repo exists)

GitHub Actions secrets on the release workflow:

- `TAURI_SIGNING_PRIVATE_KEY` = contents of `updater.key`
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` = empty/unset (passwordless
  key); set it only if the key is ever regenerated with a password

The bundler then emits `*-setup.exe.sig`; its contents go into
`latest.json` as the platform `signature` (see
`scripts/make-latest-json.py` and `.github/workflows/release.yml`,
both prepared and unverified).

## Regenerating (only before first release)

Regenerating after users install breaks their update path (old
pubkey in their binary). Before first release it is safe:
generate a new pair outside the repo, replace `pubkey` in
`tauri.conf.json`, replace the CI secret, back up the new private
key, delete the old one.
