fn main() {
    // tauri.conf.json lives in ../../src-tauri (plan layout), not in this
    // crate root, so point tauri-build at it explicitly.
    let attrs = tauri_build::Attributes::new().config_path("../../src-tauri/tauri.conf.json");
    tauri_build::try_build(attrs).expect("failed to run tauri-build");
}
