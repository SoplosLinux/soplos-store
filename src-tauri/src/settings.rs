// Settings shared between the window and the tray notifier. The window
// keeps its own copy too, but writes it here on every change so the tray
// (a separate process) reads the same check frequency and notification
// choice.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub auto_check: bool,
    pub frequency: String,
    pub notify: bool,
    /// Whether firmware (fwupd) updates are looked for at all. Turned off
    /// when the LVFS is unreachable and its answers hold the checks up.
    pub firmware_updates: bool,
    /// Whether each source is shown at all. Turned off, the Store shows
    /// nothing of it (catalog, installed apps, updates) and does not look for
    /// its updates: the user means to use another way for that source.
    pub show_flatpak: bool,
    pub show_snap: bool,
    pub show_appimage: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            auto_check: true,
            frequency: "daily".into(),
            notify: true,
            firmware_updates: true,
            show_flatpak: true,
            show_snap: true,
            show_appimage: true,
        }
    }
}

impl Settings {
    pub fn interval(&self) -> Duration {
        let hours = match self.frequency.as_str() {
            "1h" => 1,
            "6h" => 6,
            "12h" => 12,
            "weekly" => 24 * 7,
            _ => 24,
        };
        Duration::from_secs(hours * 3600)
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("soplos-store").join("settings.json"))
}

pub fn load() -> Settings {
    path()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

/// Whether firmware updates are turned on in Settings (the default).
pub fn firmware_enabled() -> bool {
    load().firmware_updates
}

/// Whether Flatpak is turned on in Settings (the default).
pub fn flatpak_enabled() -> bool {
    load().show_flatpak
}

/// Whether Snap is turned on in Settings (the default).
pub fn snap_enabled() -> bool {
    load().show_snap
}

/// Whether AppImage is turned on in Settings (the default).
pub fn appimage_enabled() -> bool {
    load().show_appimage
}

fn user_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
}

fn timer_override() -> Option<PathBuf> {
    Some(user_config_dir()?.join("systemd").join("user").join("soplos-store-updates.timer.d").join("override.conf"))
}

/// Whether the timer has to be set up again: only when the automatic check
/// or its frequency changed, or when it was never set up.
fn timer_changed(before: Option<&Settings>, auto_check: bool, frequency: &str, set_up: bool) -> bool {
    match before {
        Some(old) => old.auto_check != auto_check || (auto_check && (old.frequency != frequency || !set_up)),
        None => true,
    }
}

static TIMER: Mutex<Option<Sender<(bool, String)>>> = Mutex::new(None);

/// Sets the timer up in a thread of its own: systemctl can take seconds and
/// the window must not wait for it. One thread does them all, in order, so
/// the last change is the one that stays.
fn queue_timer(auto_check: bool, frequency: &str) {
    let mut guard = TIMER.lock().unwrap_or_else(|e| e.into_inner());
    let sender = guard.get_or_insert_with(|| {
        let (sender, receiver) = channel::<(bool, String)>();
        std::thread::spawn(move || {
            while let Ok(mut wanted) = receiver.recv() {
                // Changes made while systemctl was working: only the last counts.
                while let Ok(newer) = receiver.try_recv() {
                    wanted = newer;
                }
                sync_systemd_timer(wanted.0, &wanted.1);
            }
        });
        sender
    });
    let _ = sender.send((auto_check, frequency.to_string()));
}

fn sync_systemd_timer(auto_check: bool, frequency: &str) {
    if !auto_check {
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "stop", "soplos-store-updates.timer"])
            .status();
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "disable", "soplos-store-updates.timer"])
            .status();
        return;
    }

    let interval_str = match frequency {
        "1h" => "1h",
        "6h" => "6h",
        "12h" => "12h",
        "weekly" => "7d",
        _ => "1d",
    };

    if let Some(file) = timer_override() {
        if file.parent().is_some_and(|dir| std::fs::create_dir_all(dir).is_ok()) {
            let content = format!(
                "[Timer]\nOnUnitActiveSec=\nOnUnitActiveSec={}\n",
                interval_str
            );
            let _ = std::fs::write(file, content);
        }
    }

    let _ = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status();
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "enable", "--now", "soplos-store-updates.timer"])
        .status();
}

/// The file is written before answering, because what the window asks next
/// already reads it; the timer is left to its own thread.
#[tauri::command]
pub fn save_settings(settings: serde_json::Value) -> Result<(), String> {
    let path = path().ok_or("no home directory")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_vec_pretty(&settings).map_err(|e| e.to_string())?;
    let old = std::fs::read(&path).ok();
    if old.as_deref() != Some(&data[..]) {
        std::fs::write(&path, &data).map_err(|e| e.to_string())?;
    }
    let before = old.and_then(|data| serde_json::from_slice::<Settings>(&data).ok());

    let auto_check = settings.get("autoCheck").and_then(|v| v.as_bool()).unwrap_or(true);
    let frequency = settings.get("frequency").and_then(|v| v.as_str()).unwrap_or("daily");
    let set_up = timer_override().is_some_and(|file| file.is_file());
    if timer_changed(before.as_ref(), auto_check, frequency, set_up) {
        queue_timer(auto_check, frequency);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timer_is_only_touched_when_its_own_settings_change() {
        let daily = Settings::default();
        assert!(!timer_changed(Some(&daily), true, "daily", true));
        assert!(timer_changed(Some(&daily), true, "weekly", true));
        assert!(timer_changed(Some(&daily), false, "daily", true));
        assert!(timer_changed(Some(&daily), true, "daily", false), "never set up");
        assert!(timer_changed(None, true, "daily", true), "first start");
        let off = Settings { auto_check: false, ..Default::default() };
        assert!(!timer_changed(Some(&off), false, "weekly", false));
    }
}
