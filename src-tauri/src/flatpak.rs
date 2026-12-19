// Flatpak source: what is installed and what has updates, read with the
// flatpak command. Store data comes from Flathub (flathub.rs).

use std::collections::HashSet;
use std::path::PathBuf;

use crate::system;

pub struct Installed {
    pub id: String,
    pub name: String,
    pub summary: String,
    pub version: String,
    pub size: String,
    /// "user" or "system".
    pub scope: String,
}

/// Whether the flatpak command is installed.
pub fn present() -> bool {
    system::has_command("flatpak")
}

/// Whether the Store works with Flatpak: it is installed and not turned off
/// in Settings.
pub fn available() -> bool {
    present() && crate::settings::flatpak_enabled()
}

pub fn installed() -> Vec<Installed> {
    if !available() {
        return Vec::new();
    }
    let Some(out) = system::output("flatpak", &["list", "--app", "--columns=application,name,description,version,size,installation"]) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() < 6 || cols[0].is_empty() {
                return None;
            }
            Some(Installed {
                id: cols[0].to_string(),
                name: cols[1].to_string(),
                summary: cols[2].to_string(),
                version: cols[3].to_string(),
                size: cols[4].to_string(),
                scope: cols[5].to_string(),
            })
        })
        .collect()
}

pub fn installed_ids() -> HashSet<String> {
    installed().into_iter().map(|app| app.id).collect()
}

/// Pending updates as (ID, name, new version). Includes runtimes, since
/// they are updated together with the apps.
pub fn updates() -> Vec<(String, String, String)> {
    if !available() {
        return Vec::new();
    }
    // Both installations are asked, in parallel and each with a time
    // limit (they query the remotes over the network), and the results
    // are merged.
    let per_scope = std::thread::scope(|scope| {
        let handles: Vec<_> = ["--user", "--system"]
            .iter()
            .map(|flag| {
                scope.spawn(move || {
                    system::output_within(
                        "flatpak",
                        &["remote-ls", flag, "--updates", "--columns=application,name,version"],
                        std::time::Duration::from_secs(40),
                    )
                    .unwrap_or_default()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect::<Vec<String>>()
    });
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for out in per_scope {
        for line in out.lines() {
            let cols: Vec<&str> = line.split('\t').collect();
            let id = cols.first().map(|s| s.trim().to_string()).unwrap_or_default();
            // Locale, Debug and Sources extensions update together with the
            // app or runtime they belong to, so they are not listed.
            let is_extension = id.ends_with(".Locale") || id.ends_with(".Debug") || id.ends_with(".Sources");
            if !crate::validate::flatpak_id(&id) || is_extension || !seen.insert(id.clone()) {
                continue;
            }
            items.push((id, cols.get(1).unwrap_or(&"").to_string(), cols.get(2).unwrap_or(&"").to_string()));
        }
    }
    items
}

/// Whether the Flathub remote exists in one installation ("--user" or
/// "--system").
pub fn has_flathub(scope_flag: &str) -> bool {
    system::output("flatpak", &["remotes", scope_flag, "--columns=name"])
        .map(|out| out.lines().any(|line| line.trim() == "flathub"))
        .unwrap_or(false)
}

/// Where the Flathub remote is configured: "user", "system", "both" or "".
pub fn flathub_scope() -> String {
    if !available() {
        return String::new();
    }
    let out = system::output("flatpak", &["remotes", "--columns=name,options"]).unwrap_or_default();
    let mut user = false;
    let mut system_wide = false;
    for line in out.lines() {
        let mut cols = line.split('\t');
        if cols.next() != Some("flathub") {
            continue;
        }
        let options = cols.next().unwrap_or("");
        if options.contains("user") {
            user = true;
        } else {
            system_wide = true;
        }
    }
    match (user, system_wide) {
        (true, true) => "both".into(),
        (true, false) => "user".into(),
        (false, true) => "system".into(),
        _ => String::new(),
    }
}

/// Icon exported by an installed Flatpak app, as a data URI.
pub fn icon(id: &str, scope: &str) -> Option<String> {
    let base = if scope == "user" {
        PathBuf::from(std::env::var_os("HOME")?).join(".local/share/flatpak/exports/share/icons/hicolor")
    } else {
        PathBuf::from("/var/lib/flatpak/exports/share/icons/hicolor")
    };
    ["128x128", "256x256", "64x64", "512x512"]
        .iter()
        .map(|size| base.join(size).join("apps").join(format!("{id}.png")))
        .chain(std::iter::once(base.join("scalable/apps").join(format!("{id}.svg"))))
        .find(|path| path.is_file())
        .and_then(|path| system::file_data_uri(&path))
}

/// App IDs of the Flathub remote matching `query` in `flatpak search`,
/// which reads the translated AppStream data stored on this machine, so a
/// name or summary in the session language is found too. The environment
/// is left as it is on purpose: the language decides what is searched.
pub fn search_ids(query: &str) -> Vec<String> {
    let Ok(out) = std::process::Command::new("flatpak")
        .args(["search", "--columns=application", "--", query])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|id| id.contains('.') && !id.contains(' '))
        .map(String::from)
        .collect()
}

struct CatalogEntry {
    id: String,
    /// Words of the translated name and of the last part of the ID, folded.
    names: Vec<String>,
    /// Folded name and summary, for plain substring matches.
    text: String,
}

/// Every app of the Flathub remote with its translated name and summary,
/// read once from the AppStream data stored on this machine (a second).
fn catalog() -> &'static [CatalogEntry] {
    static CATALOG: std::sync::OnceLock<Vec<CatalogEntry>> = std::sync::OnceLock::new();
    CATALOG.get_or_init(|| {
        let Ok(out) = std::process::Command::new("flatpak")
            .args(["remote-ls", "--app", "--columns=application,name,description", "flathub"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return Vec::new();
        };
        let words = |t: &str| -> Vec<String> {
            crate::apt::fold(t).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let mut cols = line.split('\t');
                let id = cols.next()?.trim().to_string();
                let name = cols.next().unwrap_or("");
                let summary = cols.next().unwrap_or("");
                if id.is_empty() {
                    return None;
                }
                let mut names = words(name);
                names.extend(words(id.rsplit('.').next().unwrap_or("")));
                Some(CatalogEntry { text: crate::apt::fold(&format!("{name} {summary}")), id, names })
            })
            .collect()
    })
}

fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut diagonal = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let above = row[j];
            row[j] = (row[j] + 1).min(row[j - 1] + 1).min(diagonal + usize::from(a[i - 1] != b[j - 1]));
            diagonal = above;
        }
    }
    row[b.len()]
}

/// Apps whose name, ID or summary contains the words of `query`, or has a
/// name word a typo or two away from them ("colison" finds "Colisión").
pub fn fuzzy_ids(query: &str) -> Vec<String> {
    let folded = crate::apt::fold(query.trim());
    let words: Vec<&str> = folded.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(usize, &str)> = catalog()
        .iter()
        .filter_map(|app| {
            let mut score = 0;
            for word in &words {
                let allowed = match word.chars().count() {
                    0..=3 => 0,
                    4..=6 => 1,
                    _ => 2,
                };
                let best = app
                    .names
                    .iter()
                    .map(|n| if n.starts_with(word) { 0 } else { distance(n, word) })
                    .min()
                    .unwrap_or(usize::MAX);
                if best == 0 {
                    continue;
                }
                if best <= allowed {
                    score += best;
                } else if app.text.contains(word) {
                    score += 3;
                } else {
                    return None;
                }
            }
            Some((score, app.id.as_str()))
        })
        .collect();
    found.sort_by_key(|(score, _)| *score);
    found.into_iter().take(15).map(|(_, id)| id.to_string()).collect()
}
