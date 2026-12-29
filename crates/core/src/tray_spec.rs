//! Tray menu specification + tooltip (plan 1.4, Python tray.py
//! `menu_spec` / `status_text` parity). Pure data, no Tauri types:
//! the app builds real menu items from this spec and refreshes by
//! rebuilding, so order/enabled/checked are unit-tested on Linux.

use crate::names;

/// Every tray menu action. `id()` is the stable menu-item id the
/// app dispatches on (Python action strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenApp,
    Change,
    Previous,
    Like,
    Keep,
    Resume,
    NotForMe,
    OpenPin,
    Favorites,
    Settings,
    CheckUpdate,
    Update,
    SnoozeUpdate,
    RollbackUpdate,
    Exit,
}

impl TrayAction {
    pub fn id(&self) -> &'static str {
        match self {
            TrayAction::OpenApp => "open_app",
            TrayAction::Change => "change",
            TrayAction::Previous => "previous",
            TrayAction::Like => "like",
            TrayAction::Keep => "keep",
            TrayAction::Resume => "resume",
            TrayAction::NotForMe => "not_for_me",
            TrayAction::OpenPin => "open_pin",
            TrayAction::Favorites => "favorites",
            TrayAction::Settings => "settings",
            TrayAction::CheckUpdate => "check_update",
            TrayAction::Update => "update",
            TrayAction::SnoozeUpdate => "snooze_update",
            TrayAction::RollbackUpdate => "rollback_update",
            TrayAction::Exit => "exit",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "open_app" => TrayAction::OpenApp,
            "change" => TrayAction::Change,
            "previous" => TrayAction::Previous,
            "like" => TrayAction::Like,
            "keep" => TrayAction::Keep,
            "resume" => TrayAction::Resume,
            "not_for_me" => TrayAction::NotForMe,
            "open_pin" => TrayAction::OpenPin,
            "favorites" => TrayAction::Favorites,
            "settings" => TrayAction::Settings,
            "check_update" => TrayAction::CheckUpdate,
            "update" => TrayAction::Update,
            "snooze_update" => TrayAction::SnoozeUpdate,
            "rollback_update" => TrayAction::RollbackUpdate,
            "exit" => TrayAction::Exit,
            _ => return None,
        })
    }
}

/// One menu row. `action: None` is a separator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    pub label: String,
    pub action: Option<TrayAction>,
    pub enabled: bool,
    pub checked: bool,
}

impl MenuEntry {
    fn item(label: &str, action: TrayAction) -> Self {
        Self {
            label: label.to_string(),
            action: Some(action),
            enabled: true,
            checked: false,
        }
    }
    fn separator() -> Self {
        Self {
            label: "-".to_string(),
            action: None,
            enabled: true,
            checked: false,
        }
    }
}

/// Menu entries in order (plan 1.4 item 25). Keep is checked when
/// paused; Resume is enabled only when paused. When a newer release
/// is known, the update entry offers it directly; otherwise it is a
/// plain manual check.
pub fn menu_spec(paused: bool, update_version: Option<&str>) -> Vec<MenuEntry> {
    menu_spec_with_error(paused, update_version, false, false, false)
}

/// Menu with Step 9 update-error state: a failed update replaces
/// the update entry with a rollback offer (when a cached previous
/// installer exists) so the failure is visible from the tray, not
/// only in the app window.
pub fn menu_spec_with_error(
    paused: bool,
    update_version: Option<&str>,
    update_error: bool,
    rollback_available: bool,
    has_previous: bool,
) -> Vec<MenuEntry> {
    let update_entry = if update_error && rollback_available {
        MenuEntry::item("Update Failed - Roll Back", TrayAction::RollbackUpdate)
    } else if update_error {
        MenuEntry::item("Update Failed - Check for Updates", TrayAction::CheckUpdate)
    } else {
        match update_version {
            Some(version) => MenuEntry::item(
                &format!("Update Available: v{version} - Install"),
                TrayAction::Update,
            ),
            None => MenuEntry::item("Check for Updates", TrayAction::CheckUpdate),
        }
    };
    let mut keep = MenuEntry::item("Keep This Wallpaper", TrayAction::Keep);
    keep.checked = paused;
    let mut resume = MenuEntry::item("Resume Wallpaper Changes", TrayAction::Resume);
    resume.enabled = paused;
    let mut previous = MenuEntry::item("Previous Wallpaper", TrayAction::Previous);
    previous.enabled = has_previous;
    vec![
        MenuEntry::item("Open Wallpaper App", TrayAction::OpenApp),
        MenuEntry::item("Change Wallpaper Now", TrayAction::Change),
        previous,
        MenuEntry::item("I Like This Wallpaper", TrayAction::Like),
        keep,
        resume,
        MenuEntry::item("Not For Me", TrayAction::NotForMe),
        MenuEntry::item("Open Original Pin", TrayAction::OpenPin),
        MenuEntry::separator(),
        MenuEntry::item("Open Favorites Folder", TrayAction::Favorites),
        MenuEntry::item("Edit Settings", TrayAction::Settings),
        update_entry,
        MenuEntry::separator(),
        MenuEntry::item("Exit", TrayAction::Exit),
    ]
}

/// Tray tooltip: app name + queue count + paused / pending-feedback
/// state, max 127 chars (Windows NOTIFYICONDATA limit, Python parity).
pub fn tooltip(queue_count: usize, paused: bool, pending_feedback: usize) -> String {
    let mut text = format!(
        "{} - {} wallpaper(s) ready",
        names::PRODUCT_NAME,
        queue_count
    );
    if paused {
        text += " (paused)";
    }
    if pending_feedback > 0 {
        text += &format!(" - {pending_feedback} feedback pending");
    }
    text.chars().take(127).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(spec: &[MenuEntry]) -> Vec<&str> {
        spec.iter().map(|e| e.label.as_str()).collect()
    }

    #[test]
    fn menu_order_matches_plan() {
        let spec = menu_spec(false, None);
        assert_eq!(
            labels(&spec),
            [
                "Open Wallpaper App",
                "Change Wallpaper Now",
                "Previous Wallpaper",
                "I Like This Wallpaper",
                "Keep This Wallpaper",
                "Resume Wallpaper Changes",
                "Not For Me",
                "Open Original Pin",
                "-",
                "Open Favorites Folder",
                "Edit Settings",
                "Check for Updates",
                "-",
                "Exit",
            ]
        );
        // Separators carry no action; everything else does.
        for entry in &spec {
            assert_eq!(entry.action.is_none(), entry.label == "-");
        }
    }

    #[test]
    fn paused_states_keep_checked_resume_enabled() {
        let running = menu_spec(false, None);
        let keep = running
            .iter()
            .find(|e| e.action == Some(TrayAction::Keep))
            .unwrap();
        let resume = running
            .iter()
            .find(|e| e.action == Some(TrayAction::Resume))
            .unwrap();
        assert!(!keep.checked);
        assert!(!resume.enabled, "Resume disabled while rotation is on");

        let paused = menu_spec(true, None);
        let keep = paused
            .iter()
            .find(|e| e.action == Some(TrayAction::Keep))
            .unwrap();
        let resume = paused
            .iter()
            .find(|e| e.action == Some(TrayAction::Resume))
            .unwrap();
        assert!(keep.checked, "Keep checked when paused");
        assert!(resume.enabled);
        // Nothing else changes with pause state.
        for entry in &paused {
            if entry.action != Some(TrayAction::Resume)
                && entry.action != Some(TrayAction::Previous)
            {
                assert!(entry.enabled, "{} should stay enabled", entry.label);
            }
        }
    }

    #[test]
    fn update_entry_swaps_when_version_known() {
        let spec = menu_spec(false, Some("1.2.0"));
        let entry = &spec[11];
        assert_eq!(entry.label, "Update Available: v1.2.0 - Install");
        assert_eq!(entry.action, Some(TrayAction::Update));
        assert!(entry.enabled);
        // Position is stable either way (second separator, then Exit).
        assert_eq!(spec[12].action, None);
        assert_eq!(spec[13].action, Some(TrayAction::Exit));
    }

    #[test]
    fn update_error_entry_offers_rollback() {
        let spec = menu_spec_with_error(false, Some("0.2.0"), true, true, false);
        assert_eq!(spec[11].label, "Update Failed - Roll Back");
        assert_eq!(spec[11].action, Some(TrayAction::RollbackUpdate));
        let spec = menu_spec_with_error(false, None, true, false, false);
        assert_eq!(spec[11].action, Some(TrayAction::CheckUpdate));
        // No error: unchanged behaviour.
        let spec = menu_spec_with_error(false, Some("0.2.0"), false, true, false);
        assert_eq!(spec[11].action, Some(TrayAction::Update));
    }

    #[test]
    fn action_ids_round_trip() {
        for action in [
            TrayAction::OpenApp,
            TrayAction::Change,
            TrayAction::Previous,
            TrayAction::Like,
            TrayAction::Keep,
            TrayAction::Resume,
            TrayAction::NotForMe,
            TrayAction::OpenPin,
            TrayAction::Favorites,
            TrayAction::Settings,
            TrayAction::CheckUpdate,
            TrayAction::Update,
            TrayAction::SnoozeUpdate,
            TrayAction::RollbackUpdate,
            TrayAction::Exit,
        ] {
            assert_eq!(TrayAction::from_id(action.id()), Some(action));
        }
        assert_eq!(TrayAction::from_id("bogus"), None);
        assert_eq!(TrayAction::from_id(""), None);
    }

    #[test]
    fn previous_entry_enabled_only_with_previous() {
        let spec = menu_spec(false, None);
        let prev = spec
            .iter()
            .find(|e| e.action == Some(TrayAction::Previous))
            .unwrap();
        assert!(!prev.enabled, "no previous yet: disabled");
        let spec = menu_spec_with_error(false, None, false, false, true);
        let prev = spec
            .iter()
            .find(|e| e.action == Some(TrayAction::Previous))
            .unwrap();
        assert!(prev.enabled);
        assert_eq!(prev.label, "Previous Wallpaper");
    }

    #[test]
    fn tooltip_text_and_truncation() {
        assert_eq!(
            tooltip(15, false, 0),
            "Pinterest Wallpaper RS - 15 wallpaper(s) ready"
        );
        assert_eq!(
            tooltip(3, true, 2),
            "Pinterest Wallpaper RS - 3 wallpaper(s) ready (paused) - 2 feedback pending"
        );
        assert_eq!(
            tooltip(0, false, 1),
            "Pinterest Wallpaper RS - 0 wallpaper(s) ready - 1 feedback pending"
        );
        assert!(tooltip(usize::MAX, true, usize::MAX).chars().count() <= 127);
    }
}
