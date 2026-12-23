#!/bin/bash
# Type-check the Tauri app crate for Windows from Linux.
#
# The app crate cannot build on Linux (no GTK/WebKit) and a full
# Windows cross-build needs MSVC C headers (ring, via reqwest and
# tauri-plugin-updater). This harness copies the workspace, stubs
# ONLY reqwest + the updater plugin dep, and `cargo check`s the real
# app+core+win code against real Tauri 2.x for
# x86_64-pc-windows-msvc. No linking, no running: tray/window
# behaviour still verifies on a Windows PC / CI runner.
#
# Needs: rustup target x86_64-pc-windows-msvc, llvm-rc on PATH
# (tauri-winres resource compile).
set -e
SRC="$(cd "$(dirname "$0")/.." && pwd)"
DST="${APPCHECK_DIR:-$HOME/.cache/appcheck}"
rm -rf "$DST"
mkdir -p "$DST"
cd "$SRC"
git ls-files -co --exclude-standard | grep -v '^Cargo.lock$' | tar -cf - -T - | (cd "$DST" && tar -xf -)
cd "$DST"
python3 - <<'PYEOF'
for path in ["Cargo.toml", "crates/core/Cargo.toml", "crates/app/Cargo.toml"]:
    s = open(path).read()
    s = "\n".join(
        l for l in s.splitlines()
        if "reqwest" not in l and "tauri-plugin-updater" not in l
    ) + "\n"
    open(path, "w").write(s)
p = "crates/core/src/http.rs"
s = open(p).read()
start = s.index("/// Production client:")
end = s.index("#[cfg(test)]")
stub = '''/// Production client (STUB in the Windows type-check harness copy;
/// the real reqwest implementation is in the repo).
#[derive(Debug, Clone, Default)]
pub struct ReqwestClient;

impl HttpClient for ReqwestClient {
    fn get(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _max_bytes: usize,
        _timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Transport("stub".into()))
    }
    fn post_json(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _body: &[u8],
        _timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        Err(HttpError::Transport("stub".into()))
    }
}

'''
open(p, "w").write(s[:start] + stub + s[end:])

# Stub the plugin adapter with the same public API (the real
# tauri-plugin-updater wiring is in the repo; this harness only
# type-checks tray/window/commands against Tauri 2.x).
main = open("crates/app/src/main.rs").read()
main = main.replace(
    ".plugin(tauri_plugin_updater::Builder::new().build())",
    "// updater plugin stubbed out in appcheck harness copy",
)
open("crates/app/src/main.rs", "w").write(main)
open("crates/app/src/updater.rs", "w").write('''//! STUB in the Windows type-check harness copy; the real
//! tauri-plugin-updater adapter is in the repo.
use crate::runtime::Runtime;
use std::sync::Arc;
use tauri::AppHandle;

pub fn update_now(_app: &AppHandle, _runtime: &Arc<Runtime>) -> (bool, String) {
    (false, "stub".into())
}
pub fn rollback_now(_runtime: &Runtime) -> (bool, String) {
    (false, "stub".into())
}
pub fn verify_pending_on_startup(_runtime: &Runtime) -> Option<String> {
    None
}
''')
PYEOF
CARGO_TARGET_DIR="${APPCHECK_TARGET:-$HOME/.cache/appcheck-target}" \
  cargo check -p pinterest-wallpaper-rs --target x86_64-pc-windows-msvc
