//! Platform-independent core logic for Pinterest Wallpaper (Rust rewrite).
//!
//! Step 0: naming isolation. Step 1: config + data formats (plan
//! section 1.9), atomic JSON writes, cross-process file lock.
//! Step 2: feed + ranking + refill + image pipeline (plan 1.2).
//! Step 3: apply logic + feedback + shared actions (plan 1.1/1.3).
//! Step 4: CLI modes + file logging (plan 1.8).
//! Step 5: tray menu spec, update-check logic, shared dispatch (plan 1.4).
//! Step 6: window state + settings validation (plan 1.5).
//! Step 7: child-process runner + scheduled tasks/shortcut (plan 1.6).
//! Step 8: pre-logon SYSTEM apply decision logic + elevated registration.
//! Step 9: installer file contract + update install orchestration.

pub mod actions;
pub mod apply;
pub mod child;
pub mod cli;
pub mod config;
pub mod data;
pub mod dispatch;
pub mod error;
pub mod feed;
pub mod feedback;
pub mod http;
pub mod image_ops;
pub mod installer;
pub mod lock;
pub mod log;
pub mod models;
pub mod names;
pub mod paths;
pub mod preapply;
pub mod queue;
pub mod settings;
pub mod store;
pub mod tasks;
pub mod tray_spec;
pub mod ui_state;
pub mod update_check;
pub mod update_install;

pub use error::{CoreError, Result};
pub use paths::AppPaths;
