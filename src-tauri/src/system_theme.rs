// The light or dark theme of the desktop, so the window can follow it until
// the user chooses one. Every desktop says it in its own way: the XDG portal
// answers on GNOME and Plasma, Plasma also keeps its colors in kdeglobals, and
// Xfce only has the name of the GTK theme, so there the answer is a guess from
// that name.

use std::time::Duration;

use crate::system;

const LIMIT: Duration = Duration::from_secs(2);

/// The value the portal gives for `org.freedesktop.appearance color-scheme`
/// (1 dark, 2 light, 0 no preference), from the text `gdbus` prints, such as
/// `(<<uint32 1>>,)`.
fn parse_portal(text: &str) -> Option<&'static str> {
    let digits: String = text.rsplit("uint32").next()?.chars().filter(|c| c.is_ascii_digit()).collect();
    match digits.as_str() {
        "1" => Some("dark"),
        "2" => Some("light"),
        _ => None,
    }
}

/// `org.gnome.desktop.interface color-scheme`, as `gsettings` prints it.
fn parse_gnome(text: &str) -> Option<&'static str> {
    match text.trim().trim_matches('\'') {
        "prefer-dark" => Some("dark"),
        "prefer-light" => Some("light"),
        _ => None,
    }
}

/// Whether a theme is dark, judged by its name. It is only a guess: it is
/// what an Xfce theme gives, or a GNOME one when the scheme says nothing.
fn name_is_dark(name: &str) -> bool {
    let lower = name.to_lowercase();
    ["dark", "nokto", "black", "night", "noir"].iter().any(|word| lower.contains(word))
}

/// A color "r,g,b" of kdeglobals is dark when its brightness is low.
fn rgb_is_dark(text: &str) -> Option<bool> {
    let parts: Vec<f64> = text.trim().split(',').filter_map(|p| p.trim().parse::<f64>().ok()).collect();
    if parts.len() < 3 {
        return None;
    }
    let luminance = 0.2126 * parts[0] + 0.7152 * parts[1] + 0.0722 * parts[2];
    Some(luminance < 128.0)
}

fn portal() -> Option<&'static str> {
    let text = system::output_within(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.freedesktop.appearance",
            "color-scheme",
        ],
        LIMIT,
    )?;
    parse_portal(&text)
}

fn gnome() -> Option<&'static str> {
    let scheme = system::output_within("gsettings", &["get", "org.gnome.desktop.interface", "color-scheme"], LIMIT)?;
    parse_gnome(&scheme)
}

fn gtk_theme_name() -> Option<String> {
    let name = system::output_within("gsettings", &["get", "org.gnome.desktop.interface", "gtk-theme"], LIMIT)?;
    Some(name.trim().trim_matches('\'').to_string()).filter(|n| !n.is_empty())
}

/// `gtk-application-prefer-dark-theme` or, failing that, the name of
/// `gtk-theme-name`, from the text of a GTK `settings.ini`.
fn parse_gtk_settings(text: &str) -> Option<&'static str> {
    let mut theme: Option<&str> = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let value = value.trim();
        match key.trim() {
            "gtk-application-prefer-dark-theme" if matches!(value, "1" | "true") => return Some("dark"),
            "gtk-theme-name" => theme = Some(value),
            _ => {}
        }
    }
    theme.filter(|n| !n.is_empty()).map(|n| if name_is_dark(n) { "dark" } else { "light" })
}

/// Desktops without settings daemon, such as Sway, keep the GTK theme in
/// the settings file of GTK 3 or GTK 4 in the user's config folder.
fn gtk_settings_file() -> Option<&'static str> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))?;
    ["gtk-4.0", "gtk-3.0"].iter().find_map(|dir| {
        std::fs::read_to_string(base.join(dir).join("settings.ini")).ok().and_then(|t| parse_gtk_settings(&t))
    })
}

fn plasma() -> Option<&'static str> {
    for tool in ["kreadconfig6", "kreadconfig5"] {
        if !system::has_command(tool) {
            continue;
        }
        let color = system::output_within(tool, &["--file", "kdeglobals", "--group", "Colors:Window", "--key", "BackgroundNormal"], LIMIT)?;
        if let Some(dark) = rgb_is_dark(&color) {
            return Some(if dark { "dark" } else { "light" });
        }
    }
    None
}

fn xfce() -> Option<&'static str> {
    let name = system::output_within("xfconf-query", &["-c", "xsettings", "-p", "/Net/ThemeName"], LIMIT)?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    Some(if name_is_dark(name) { "dark" } else { "light" })
}

/// "dark" or "light" as the desktop has it, None when it cannot be told.
pub fn detect() -> Option<&'static str> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_lowercase();
    if desktop.contains("xfce") {
        return xfce().or_else(portal);
    }
    if desktop.contains("kde") || desktop.contains("plasma") {
        return portal().or_else(plasma);
    }
    // Sway and the other desktops with no settings daemon: the portal when
    // there is one, then GNOME's settings, then the GTK settings file.
    portal().or_else(gnome).or_else(gtk_settings_file).or_else(|| gtk_theme_name().map(|n| if name_is_dark(&n) { "dark" } else { "light" }))
}

/// The theme of the desktop, "dark" or "light"; None when it cannot be told.
#[tauri::command]
pub async fn get_system_theme() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| detect().map(String::from)).await.ok().flatten()
}

/// Tells the window when the desktop changes its GTK theme, the only sign Xfce
/// gives. The other desktops also say it through the XDG portal, which Tauri
/// listens to by itself. Called once, from the main thread.
pub fn watch_gtk_theme(app: tauri::AppHandle) {
    use gtk::prelude::GtkSettingsExt;
    use tauri::Emitter;
    if let Some(settings) = gtk::Settings::default() {
        settings.connect_gtk_theme_name_notify(move |_| {
            let _ = app.emit("desktop-theme-changed", ());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_portal_answer_is_dark_light_or_nothing() {
        assert_eq!(parse_portal("(<<uint32 1>>,)"), Some("dark"));
        assert_eq!(parse_portal("(<<uint32 2>>,)\n"), Some("light"));
        assert_eq!(parse_portal("(<<uint32 0>>,)"), None);
        assert_eq!(parse_portal(""), None);
    }

    #[test]
    fn the_gtk_settings_file_says_dark_or_light() {
        assert_eq!(parse_gtk_settings("[Settings]\ngtk-theme-name=Adwaita\ngtk-application-prefer-dark-theme=1\n"), Some("dark"));
        assert_eq!(parse_gtk_settings("[Settings]\ngtk-theme-name = Nokto\n"), Some("dark"));
        assert_eq!(parse_gtk_settings("[Settings]\ngtk-theme-name=Adwaita\ngtk-application-prefer-dark-theme=0\n"), Some("light"));
        assert_eq!(parse_gtk_settings("[Settings]\n"), None);
    }

    #[test]
    fn gnome_says_its_scheme_in_words() {
        assert_eq!(parse_gnome("'prefer-dark'\n"), Some("dark"));
        assert_eq!(parse_gnome("'prefer-light'"), Some("light"));
        assert_eq!(parse_gnome("'default'"), None);
    }

    #[test]
    fn a_dark_theme_is_told_by_its_name() {
        for name in ["Adwaita-dark", "Arc-Dark", "Nordic-darker", "Mint-Y-Dark-Aqua", "Materia-dark-compact", "Nokto"] {
            assert!(name_is_dark(name), "{name}");
        }
        for name in ["Adwaita", "Arc", "Greybird", "Mint-Y", "Breeze"] {
            assert!(!name_is_dark(name), "{name}");
        }
    }

    #[test]
    fn plasma_colors_are_told_by_their_brightness() {
        assert_eq!(rgb_is_dark("239,240,241"), Some(false));
        assert_eq!(rgb_is_dark("35,38,41"), Some(true));
        assert_eq!(rgb_is_dark("nothing"), None);
    }
}
