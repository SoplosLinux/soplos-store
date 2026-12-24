// APT source: Debian's AppStream metadata (DEP-11), which apt already
// downloads to /var/lib/apt/lists with every "apt update", plus dpkg and
// apt for what is installed and what can be upgraded.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_yaml::Value;

use crate::models::{Link, ReleaseInfo, RemovalPlan};
use crate::{odrs, system, text, validate};

const LISTS_DIR: &str = "/var/lib/apt/lists";

#[derive(Clone, Default)]
pub struct AptApp {
    pub id: String,
    pub package: String,
    pub name: String,
    pub summary: String,
    pub description: Vec<String>,
    pub developer: String,
    pub license: String,
    pub homepage: String,
    pub icon: Option<String>,
    pub screenshots: Vec<String>,
    pub categories: Vec<String>,
    /// Lowercase, accent-free text the search looks in: the app's name,
    /// keywords and summary in every language the metadata has, so the
    /// app is found whatever language it is searched in.
    pub search_text: Vec<String>,
    pub version: String,
    /// Desktop file names without ".desktop", e.g. "thunderbird".
    pub desktop_ids: Vec<String>,
    pub links: Vec<Link>,
    pub release: Option<ReleaseInfo>,
}

/// Everything read from the DEP-11 files, with the lookup tables built on
/// top of it. Built once and kept for the whole run; parsing all the files
/// takes a few seconds, so it is started in the background when the app
/// opens. After a refresh of the package lists it is built again.
pub struct Database {
    pub apps: HashMap<String, AptApp>,
    by_package: HashMap<String, String>,
    /// Other keys an app can be found by: its ID in lowercase and its
    /// desktop file names.
    ids: HashMap<String, String>,
    /// Exact app names, only when no other app shares the name.
    names: HashMap<String, String>,
}

static DATABASE: Mutex<Option<&'static Database>> = Mutex::new(None);

fn build_database() -> Database {
    let apps = build_index();
    let by_package = apps.values().map(|app| (app.package.clone(), app.id.clone())).collect();
    let mut ids = HashMap::new();
    let mut names: HashMap<String, Option<String>> = HashMap::new();
    for app in apps.values() {
        ids.insert(app.id.to_lowercase(), app.id.clone());
        for desktop in &app.desktop_ids {
            ids.entry(desktop.to_lowercase()).or_insert_with(|| app.id.clone());
        }
        let name = normalize_name(&app.name);
        if name.len() >= 4 {
            names.entry(name).and_modify(|existing| *existing = None).or_insert_with(|| Some(app.id.clone()));
        }
    }
    Database { apps, by_package, ids, names: names.into_iter().filter_map(|(k, v)| v.map(|id| (k, id))).collect() }
}

/// The current database. Each rebuild is kept alive for the rest of the
/// run (refreshes are rare, so the old copy is simply left behind).
fn db() -> &'static Database {
    let mut guard = DATABASE.lock().unwrap_or_else(|e| e.into_inner());
    *guard.get_or_insert_with(|| Box::leak(Box::new(build_database())))
}

/// Reads the DEP-11 files again, after the package lists were refreshed.
pub fn reload() {
    let fresh: &'static Database = Box::leak(Box::new(build_database()));
    *DATABASE.lock().unwrap_or_else(|e| e.into_inner()) = Some(fresh);
}

/// Every desktop application known to apt, by AppStream ID.
pub fn index() -> &'static HashMap<String, AptApp> {
    &db().apps
}

pub fn normalize_name(name: &str) -> String {
    name.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// The Debian app matching an AppStream ID from another source (Flathub),
/// falling back to the desktop file name and then the exact app name,
/// since Debian and Flathub do not always use the same ID
/// (org.videolan.vlc vs org.videolan.VLC, thunderbird.desktop vs
/// org.mozilla.Thunderbird).
pub fn find(id: &str, name: &str) -> Option<&'static AptApp> {
    let db = db();
    if let Some(app) = db.apps.get(id) {
        return Some(app);
    }
    let lower = odrs::normalize(id).to_lowercase();
    let last = lower.rsplit('.').next().unwrap_or(&lower).to_string();
    [lower, last]
        .iter()
        .find_map(|key| db.ids.get(key))
        .or_else(|| db.names.get(&normalize_name(name)))
        .and_then(|real| db.apps.get(real))
}

pub fn app_for_package(package: &str) -> Option<&'static AptApp> {
    let db = db();
    db.by_package.get(package).and_then(|id| db.apps.get(id))
}

fn refreshed_stamp() -> std::path::PathBuf {
    crate::cache::dir("").join("lists-refreshed")
}

/// Records that this app just refreshed the package lists. apt gives the
/// downloaded files the date of the server, not the date of the download,
/// and Debian has no stamp of its own, so the file dates alone cannot say
/// when the lists were last refreshed.
pub fn mark_refreshed() {
    let _ = std::fs::write(refreshed_stamp(), b"");
}

/// State of the package lists: seconds since they were last refreshed
/// (None when they never were) and how many desktop apps the Debian
/// metadata holds. The most recent of this app's own stamp and the newest
/// list file is used: a file is never older than the refresh that
/// produced it, so it is a lower bound for refreshes made in a terminal.
pub fn lists_status() -> (Option<u64>, usize) {
    let newest_file = std::fs::read_dir(LISTS_DIR)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.ends_with("InRelease") || name.contains("_Packages") || name.ends_with("Release")
        })
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max();
    let own_stamp = std::fs::metadata(refreshed_stamp()).ok().and_then(|m| m.modified().ok());
    let latest = [newest_file, own_stamp].into_iter().flatten().max();
    let age = latest.and_then(|at| SystemTime::now().duration_since(at).ok()).map(|d| d.as_secs());
    (age, db().apps.len())
}

/// Size of a package as (download, installed) in bytes, from apt's cache.
pub fn package_sizes(package: &str) -> Option<(u64, u64)> {
    let out = system::output("apt-cache", &["show", "--no-all-versions", package])?;
    let mut download = None;
    let mut installed = None;
    for line in out.lines() {
        if let Some(value) = line.strip_prefix("Size: ") {
            download = value.trim().parse::<u64>().ok();
        } else if let Some(value) = line.strip_prefix("Installed-Size: ") {
            installed = value.trim().parse::<u64>().ok().map(|kib| kib * 1024);
        }
    }
    Some((download?, installed?))
}

fn build_index() -> HashMap<String, AptApp> {
    let lang = system::language();
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(LISTS_DIR) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.contains("_dep11_Components-") || !name.ends_with(".yml.gz") {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut content = String::new();
        if flate2::read::GzDecoder::new(file).read_to_string(&mut content).is_err() {
            continue;
        }
        parse_components(&content, &lang, &mut map);
    }
    map
}

fn parse_components(content: &str, lang: &str, map: &mut HashMap<String, AptApp>) {
    let mut media_base = String::new();
    // Files without a "%YAML" line (third-party repositories) start with
    // the document marker itself, which would hide the header.
    let content = content.strip_prefix("---\n").unwrap_or(content);
    // Each component is its own YAML document; parsing them one by one
    // means a single malformed entry cannot hide the rest of the file.
    for stanza in content.split("\n---\n") {
        if stanza.starts_with('%') {
            continue;
        }
        let is_header = stanza.starts_with("File:");
        if !is_header && !stanza.starts_with("Type: desktop-application") && !stanza.contains("\nType: desktop-application") {
            continue;
        }
        let Ok(value) = serde_yaml::from_str::<Value>(stanza) else {
            continue;
        };
        if is_header {
            media_base = string(value.get("MediaBaseUrl")).trim_end_matches('/').to_string();
            continue;
        }
        let id = odrs::normalize(&string(value.get("ID")));
        let package = string(value.get("Package"));
        if id.is_empty() || package.is_empty() || map.contains_key(&id) {
            continue;
        }
        let app = AptApp {
            id: id.clone(),
            package,
            name: localized(value.get("Name"), lang),
            summary: localized(value.get("Summary"), lang),
            description: text::html_paragraphs(&localized(value.get("Description"), lang)),
            developer: {
                let name = localized(value.get("Developer").and_then(|d| d.get("name")), lang);
                if name.is_empty() { localized(value.get("DeveloperName"), lang) } else { name }
            },
            license: string(value.get("ProjectLicense")),
            homepage: string(value.get("Url").and_then(|u| u.get("homepage"))),
            icon: icon_url(&value, &media_base),
            screenshots: screenshot_urls(&value, &media_base),
            categories: strings(value.get("Categories")),
            search_text: search_text(&value),
            version: value
                .get("Releases")
                .and_then(|r| r.as_sequence())
                .and_then(|r| r.first())
                .map(|r| string(r.get("version")))
                .unwrap_or_default(),
            desktop_ids: strings(value.get("Launchable").and_then(|l| l.get("desktop-id")))
                .into_iter()
                .map(|d| odrs::normalize(&d).to_string())
                .collect(),
            links: links(&value),
            release: release(&value, lang),
        };
        map.insert(id, app);
    }
}

/// Project links by kind: homepage, help, bugtracker, donation, source.
fn links(value: &Value) -> Vec<Link> {
    let Some(urls) = value.get("Url") else {
        return Vec::new();
    };
    [("homepage", "homepage"), ("help", "help"), ("bugtracker", "bugtracker"), ("donation", "donation"), ("vcs-browser", "source")]
        .iter()
        .filter_map(|(key, kind)| {
            let url = string(urls.get(*key));
            url.starts_with("https://").then(|| Link { kind: kind.to_string(), url })
        })
        .collect()
}

/// Latest release: version, date and its notes.
fn release(value: &Value, lang: &str) -> Option<ReleaseInfo> {
    let latest = value.get("Releases")?.as_sequence()?.first()?;
    let version = string(latest.get("version"));
    if version.is_empty() {
        return None;
    }
    let date = latest.get("unix-timestamp").and_then(|t| t.as_u64()).map(system::date_from_secs).unwrap_or_default();
    let notes = text::html_paragraphs(&localized(latest.get("description"), lang));
    Some(ReleaseInfo { version, date, notes })
}

fn string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_sequence())
        .map(|list| list.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// Lowercase without accents, so "calculadora" finds "Calculadora" and
/// "camara" finds "Cámara".
pub fn fold(text: &str) -> String {
    text.chars()
        .flat_map(|c| c.to_lowercase())
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' => 'a',
            'é' | 'è' | 'ê' | 'ë' | 'ē' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'ī' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ō' => 'o',
            'ú' | 'ù' | 'û' | 'ü' | 'ū' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            _ => c,
        })
        .collect()
}

/// True when the words differ by at most one letter added, removed or
/// changed.
fn close(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Greater => i += 1,
            std::cmp::Ordering::Less => j += 1,
            _ => {
                i += 1;
                j += 1;
            }
        }
    }
    edits + (a.len() - i) + (b.len() - j) <= 1
}

/// Name, keywords and summary in every language of the component.
fn search_text(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for field in ["Name", "Summary"] {
        if let Some(map) = value.get(field).and_then(|m| m.as_mapping()) {
            out.extend(map.values().filter_map(|v| v.as_str()).map(fold));
        }
    }
    if let Some(map) = value.get("Keywords").and_then(|m| m.as_mapping()) {
        for list in map.values() {
            out.extend(strings(Some(list)).iter().map(|k| fold(k)));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Text in the session language, falling back to the untranslated one.
fn localized(value: Option<&Value>, lang: &str) -> String {
    let Some(map) = value else {
        return String::new();
    };
    string(map.get(lang).or_else(|| map.get("C")))
}

fn icon_url(value: &Value, base: &str) -> Option<String> {
    let remote = value.get("Icon")?.get("remote")?.as_sequence()?;
    let urls: Vec<&str> = remote.iter().filter_map(|e| e.get("url").and_then(|u| u.as_str())).collect();
    let best = urls.iter().find(|u| u.contains("128x128")).or_else(|| urls.last())?;
    Some(format!("{base}/{best}"))
}

fn screenshot_urls(value: &Value, base: &str) -> Vec<String> {
    let Some(list) = value.get("Screenshots").and_then(|s| s.as_sequence()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|shot| {
            let thumbnails: Vec<&str> = shot
                .get("thumbnails")
                .and_then(|t| t.as_sequence())
                .map(|t| t.iter().filter_map(|e| e.get("url").and_then(|u| u.as_str())).collect())
                .unwrap_or_default();
            // 1248 px looks sharp in the large banners; 752 px is the fallback.
            let thumbnail = thumbnails
                .iter()
                .find(|u| u.contains("_1248x"))
                .or_else(|| thumbnails.iter().find(|u| u.contains("_752x")))
                .copied();
            let url = thumbnail.or_else(|| shot.get("source-image").and_then(|s| s.get("url")).and_then(|u| u.as_str()))?;
            Some(format!("{base}/{url}"))
        })
        .take(5)
        .collect()
}

type InstalledMap = Arc<HashMap<String, (String, u64)>>;

static INSTALLED_CACHE: Mutex<Option<(Instant, InstalledMap)>> = Mutex::new(None);

/// Forgets the cached list after an install, removal or upgrade.
pub fn invalidate_installed() {
    *INSTALLED_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Installed packages: name -> (version, installed size in KiB). Kept for
/// a few seconds so one screen does not call dpkg-query several times.
pub fn installed_packages() -> InstalledMap {
    let mut guard = INSTALLED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, data)) = guard.as_ref() {
        if at.elapsed() < Duration::from_secs(20) {
            return data.clone();
        }
    }
    let mut map = HashMap::new();
    if let Some(out) = system::output("dpkg-query", &["-W", "-f=${db:Status-Abbrev}\t${Package}\t${Version}\t${Installed-Size}\n"]) {
        for line in out.lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 4 || !parts[0].starts_with("ii") {
                continue;
            }
            map.insert(parts[1].to_string(), (parts[2].to_string(), parts[3].trim().parse().unwrap_or(0)));
        }
    }
    let data = Arc::new(map);
    *guard = Some((Instant::now(), data.clone()));
    data
}

/// Solver the plan is made with. The `apt` command uses the 3.0 solver, which
/// holds back an upgrade that needs a package to be replaced (a renamed
/// library, say); the older "internal" solver replaces it. That is the one
/// PackageKit uses, so it is the plan GNOME Software shows. Switching solver
/// is changing this one value.
pub const SOLVER_OPTION: &str = "APT::Solver=internal";

/// What a simulated upgrade would do, read from the "Inst" and "Remv" lines
/// apt prints (those lines are the same in every language).
#[derive(Debug, Default)]
pub struct UpgradePlan {
    /// Installed packages that get a new version: (name, installed version, new version).
    pub updates: Vec<(String, String, String)>,
    /// Packages that are not installed and would come in: (name, version).
    pub added: Vec<(String, String)>,
    /// Installed packages that would go: (name, installed version).
    pub removed: Vec<(String, String)>,
}

/// Name as the rest of the app knows it: without the ":arch" apt adds to
/// packages of another architecture.
fn plain_name(name: &str) -> String {
    name.split(':').next().unwrap_or(name).to_string()
}

/// First word of what follows "(" in an "Inst" line: the new version.
fn new_version(tail: &str) -> String {
    tail.split_whitespace().next().unwrap_or("").to_string()
}

fn parse_plan(output: &str) -> UpgradePlan {
    let mut plan = UpgradePlan::default();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("Inst ") {
            let Some((name, rest)) = rest.split_once(' ') else {
                continue;
            };
            if let Some(after) = rest.strip_prefix('[') {
                // Inst nano [9.2-1] (9.3-1 Debian:testing [amd64])
                if let Some((old, tail)) = after.split_once("] (") {
                    plan.updates.push((plain_name(name), old.to_string(), new_version(tail)));
                }
            } else if let Some(tail) = rest.strip_prefix('(') {
                // Inst libavcodec-extra63 (7:9.0.2-4 Debian:testing [amd64])
                plan.added.push((plain_name(name), new_version(tail)));
            }
        } else if let Some(rest) = line.strip_prefix("Remv ") {
            // Remv libavcodec63 [7:9.0.2-4] [packages that depend on it]
            let Some((name, rest)) = rest.split_once(' ') else {
                continue;
            };
            let old = rest.strip_prefix('[').and_then(|r| r.split_once(']')).map(|(version, _)| version).unwrap_or("");
            plan.removed.push((plain_name(name), old.to_string()));
        }
    }
    plan
}

/// The plan of `apt-get -s <args>`; None when apt could not make one.
fn simulate(args: &[&str]) -> Option<UpgradePlan> {
    let mut full = vec!["-s", "-o", SOLVER_OPTION];
    full.extend_from_slice(args);
    system::output("apt-get", &full).map(|out| parse_plan(&out))
}

/// The plan of a full upgrade of the system.
pub fn upgrade_plan() -> Option<UpgradePlan> {
    simulate(&["dist-upgrade"])
}

/// The plan of upgrading only these packages.
pub fn install_plan(packages: &[String]) -> Option<UpgradePlan> {
    let mut args = vec!["install", "--only-upgrade"];
    args.extend(packages.iter().map(String::as_str));
    simulate(&args)
}

/// What the lists of the last "apt update" ask for: the packages to upgrade
/// as (name, installed version, new version), and the ones that come in and go
/// out with them. Only what the plan of a full upgrade upgrades is listed: the
/// others are held back by dependencies, cannot be installed and only make the
/// notification come back. When apt cannot make a plan the updates are the ones
/// apt prints, and nothing comes in or goes out.
pub fn pending() -> UpgradePlan {
    match upgrade_plan() {
        Some(mut plan) => {
            plan.updates.sort();
            plan.added.sort();
            plan.removed.sort();
            plan
        }
        None => UpgradePlan { updates: listed_upgradable(), ..Default::default() },
    }
}

fn listed_upgradable() -> Vec<(String, String, String)> {
    let Some(out) = system::output("apt", &["list", "--upgradable"]) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|line| {
            let (name, rest) = line.split_once('/')?;
            let new_version = rest.split_whitespace().nth(1)?.to_string();
            let old_version = line.rsplit_once("from: ").map(|(_, v)| v.trim_end_matches(']').to_string()).unwrap_or_default();
            Some((name.to_string(), old_version, new_version))
        })
        .collect()
}

pub fn search(query: &str) -> Vec<&'static AptApp> {
    let q = fold(query.trim());
    let words: Vec<&str> = q.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(u8, &AptApp)> = index()
        .values()
        .filter_map(|app| {
            let name = fold(&app.name);
            let package = app.package.to_lowercase();
            // Names in every language, so the English name finds an app
            // shown in Spanish and the other way round.
            let in_names = |f: &dyn Fn(&str) -> bool| f(&name) || app.search_text.iter().any(|t| f(t));
            let score = if name == q || package == q || app.search_text.iter().any(|t| *t == q) {
                0
            } else if in_names(&|n| n.starts_with(&q)) {
                1
            } else if name.contains(&q) || package.contains(&q) || app.search_text.iter().any(|t| t.contains(&q)) {
                2
            } else if words.len() > 1
                && words.iter().all(|w| {
                    name.contains(w) || package.contains(w) || app.search_text.iter().any(|t| t.contains(w))
                })
            {
                3
            } else if q.chars().count() >= 5
                && std::iter::once(name.as_str())
                    .chain(app.search_text.iter().map(|t| t.as_str()))
                    .any(|t| t.split(|c: char| !c.is_alphanumeric()).any(|w| close(w, &q)))
            {
                // One letter off: "colision" finds "Collision".
                4
            } else {
                return None;
            };
            Some((score, app))
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    found.into_iter().take(40).map(|(_, app)| app).collect()
}

/// Starts the ID of a package that has no app entry in the metadata (icon
/// themes, wallpapers, terminal tools): "deb:soplos-icons".
pub const PACKAGE_PREFIX: &str = "deb:";

const MAX_PACKAGES: usize = 40;

/// Output of apt-cache with the descriptions in the language of the app when
/// they are translated. The names of the fields never are.
fn apt_cache(args: &[&str]) -> Option<String> {
    let result = std::process::Command::new("apt-cache")
        .args(["-o", &format!("Acquire::Languages::={}", system::language()), "-o", "Acquire::Languages::=en"])
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    result.status.success().then(|| String::from_utf8_lossy(&result.stdout).into_owned())
}

/// The words of a search as patterns for the names of packages; None when
/// they cannot be part of one.
fn name_patterns(query: &str) -> Option<Vec<String>> {
    let folded = fold(query.trim());
    let words: Vec<&str> = folded.split_whitespace().collect();
    let valid = |w: &&str| w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.'));
    if words.iter().map(|w| w.len()).sum::<usize>() < 2 || !words.iter().all(valid) {
        return None;
    }
    // apt-cache takes regular expressions, where these two mean something else.
    Some(words.iter().map(|w| w.replace('.', "[.]").replace('+', "[+]")).collect())
}

/// Orders what `apt-cache search` found: the exact name, the names that start
/// like it and the rest; in each group the packages for developers go last.
fn rank_packages(output: &str, query: &str) -> Vec<(String, String)> {
    let wanted = fold(query).split_whitespace().collect::<Vec<_>>().join("-");
    let mut found: Vec<(u8, bool, String, String)> = output
        .lines()
        .filter_map(|line| {
            let (name, summary) = line.split_once(" - ")?;
            let group = if name == wanted {
                0
            } else if name.starts_with(&wanted) {
                1
            } else {
                2
            };
            let technical = ["-dev", "-dbg", "-dbgsym", "-doc"].iter().any(|end| name.ends_with(end));
            validate::apt_package(name).then(|| (group, technical, name.to_string(), summary.trim().to_string()))
        })
        .collect();
    found.sort();
    found.dedup_by(|a, b| a.2 == b.2);
    found.into_iter().map(|(_, _, name, summary)| (name, summary)).collect()
}

/// Packages with the words of the search in their name, as (name, summary).
pub fn search_packages(query: &str) -> Vec<(String, String)> {
    let Some(patterns) = name_patterns(query) else {
        return Vec::new();
    };
    let mut args = vec!["search", "--names-only"];
    args.extend(patterns.iter().map(String::as_str));
    rank_packages(&apt_cache(&args).unwrap_or_default(), query)
}

/// The first ones that are not already in the results as an app.
pub fn without_shown(found: Vec<(String, String)>, shown: &std::collections::HashSet<String>) -> Vec<(String, String)> {
    found.into_iter().filter(|(name, _)| !shown.contains(name)).take(MAX_PACKAGES).collect()
}

/// What apt knows of a package.
#[derive(Debug, Default, PartialEq)]
pub struct PackageInfo {
    pub version: String,
    pub homepage: String,
    pub summary: String,
    pub description: Vec<String>,
    pub download: u64,
    pub installed: u64,
}

fn parse_package(output: &str) -> PackageInfo {
    let mut info = PackageInfo::default();
    let mut in_description = false;
    let mut paragraph = String::new();
    // Only the first block: the version apt would install.
    for line in output.lines().take_while(|line| !line.is_empty()) {
        if let Some(text) = line.strip_prefix(' ') {
            if !in_description {
                continue;
            }
            let trimmed = text.trim();
            let bullet = ["* ", "- ", "+ "].iter().find_map(|mark| trimmed.strip_prefix(mark)).filter(|_| text.starts_with(' ') || trimmed.starts_with("* "));
            if trimmed == "." || bullet.is_some() {
                info.description.push(std::mem::take(&mut paragraph));
            }
            if trimmed != "." {
                if !paragraph.is_empty() {
                    paragraph.push(' ');
                }
                match bullet {
                    Some(item) => paragraph.push_str(&format!("• {}", item.trim())),
                    None => paragraph.push_str(trimmed),
                }
            }
            continue;
        }
        in_description = false;
        let Some((key, value)) = line.split_once(':') else { continue };
        let value = value.trim();
        match key {
            "Version" => info.version = value.to_string(),
            "Homepage" => info.homepage = value.to_string(),
            "Size" => info.download = value.parse().unwrap_or(0),
            "Installed-Size" => info.installed = value.parse::<u64>().unwrap_or(0) * 1024,
            _ if key == "Description" || (key.starts_with("Description-") && key != "Description-md5") => {
                info.summary = value.to_string();
                in_description = true;
            }
            _ => {}
        }
    }
    info.description.push(paragraph);
    info.description.retain(|text| !text.is_empty());
    info
}

pub fn package_info(package: &str) -> Option<PackageInfo> {
    if !validate::apt_package(package) {
        return None;
    }
    let info = parse_package(&apt_cache(&["show", "--no-all-versions", package])?);
    (!info.version.is_empty()).then_some(info)
}

/// Reads a simulated removal: what goes besides `packages`, and whether apt
/// warns that something the system needs is among it.
fn parse_removal(output: &str, packages: &[String]) -> RemovalPlan {
    let mut also: Vec<String> = parse_plan(output).removed.into_iter().map(|(name, _)| name).filter(|name| !packages.contains(name)).collect();
    also.sort();
    also.dedup();
    RemovalPlan { also, essential: output.contains("essential packages will be removed") }
}

/// What removing these packages would do, without doing it. None when apt
/// cannot tell. With the same solver the removal itself uses.
pub fn removal_plan(packages: &[String]) -> Option<RemovalPlan> {
    if packages.is_empty() || !packages.iter().all(|p| validate::apt_package(p)) {
        return None;
    }
    let mut args = vec!["-s", "remove"];
    args.extend(packages.iter().map(String::as_str));
    system::output("apt-get", &args).map(|out| parse_removal(&out, packages))
}

/// Apps whose AppStream categories include `category` (e.g. "Graphics").
pub fn in_category(category: &str) -> Vec<&'static AptApp> {
    index().values().filter(|app| app.categories.iter().any(|c| c == category)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_folds_accents_and_tolerates_a_typo() {
        assert_eq!(fold("Colisión Cámara"), "colision camara");
        assert!(close("collision", "colision"));
        assert!(!close("collision", "colisiones"));
        assert!(!close("vlc", "gimp"));
    }

    #[test]
    fn package_names_are_searched_as_they_are_written() {
        assert_eq!(name_patterns("Soplos Icons"), Some(vec!["soplos".to_string(), "icons".to_string()]));
        assert_eq!(name_patterns("g++"), Some(vec!["g[+][+]".to_string()]));
        assert_eq!(name_patterns("python3.14"), Some(vec!["python3[.]14".to_string()]));
        for none in ["", " ", "a", "добро", "foo;bar", "$(reboot)", ".*("] {
            assert_eq!(name_patterns(none), None, "{none}");
        }
    }

    #[test]
    fn the_exact_package_comes_first_then_the_ones_that_start_like_it() {
        let found = "\
tela-soplos-icons - Tela, in the Soplos colors
soplos-icons-dev - Files for developers
soplos-icons-extra - More icons - many
soplos-icons - Soplos Icons
soplos-icons - Soplos Icons
";
        let ranked = rank_packages(found, "Soplos Icons");
        let names: Vec<&str> = ranked.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["soplos-icons", "soplos-icons-extra", "soplos-icons-dev", "tela-soplos-icons"]);
        assert_eq!(ranked[1].1, "More icons - many");
        let shown = ["soplos-icons".to_string()].into_iter().collect();
        assert_eq!(without_shown(ranked, &shown)[0].0, "soplos-icons-extra");
    }

    #[test]
    fn a_package_page_is_read_from_apt() {
        let info = parse_package("\
Package: demo
Version: 1.0.1-3
Installed-Size: 10
Depends: a,
 b
Description-es: Un resumen
 Primera línea
 y la segunda.
 .
 Trae:
  * uno que
    sigue
  * dos
Description-md5: 123
Homepage: https://example.org/x
Size: 430068

Package: demo
Version: 0.9
");
        assert_eq!(info.version, "1.0.1-3");
        assert_eq!(info.summary, "Un resumen");
        assert_eq!(info.description, ["Primera línea y la segunda.", "Trae:", "• uno que sigue", "• dos"]);
        assert_eq!((info.download, info.installed), (430068, 10240));
        assert_eq!(info.homepage, "https://example.org/x");
    }

    #[test]
    fn a_removal_says_what_else_goes_and_if_the_system_needs_it() {
        let bash = "\
WARNING: The following essential packages will be removed.
This should NOT be done unless you know exactly what you are doing!
  bash
Remv soplos-debug [1.0.0-3]
Remv bash [5.3-4+b1]
";
        let asked = ["bash".to_string()];
        assert_eq!(parse_removal(bash, &asked), RemovalPlan { also: vec!["soplos-debug".into()], essential: true });
        let icons = ["soplos-icons".to_string()];
        assert_eq!(parse_removal("Remv soplos-icons [1.0.1-3]\n", &icons), RemovalPlan::default());
        assert_eq!(removal_plan(&["--help".to_string()]), None);
    }

    // The next one only asks apt (simulation), but it needs Debian's lists.
    #[test]
    #[ignore = "needs the package lists of Soplos"]
    fn finds_a_package_without_metadata() {
        let start = Instant::now();
        let found = search_packages("soplos-icons");
        println!("{found:?} in {:?}", start.elapsed());
        assert_eq!(found[0].0, "soplos-icons");
        println!("{:?}", package_info("soplos-icons").unwrap());
        for package in ["soplos-icons", "bash", "systemd-sysv", "libgtk-3-0t64"] {
            let plan = removal_plan(&[package.to_string()]).unwrap();
            println!("{package}: {} more, essential {}", plan.also.len(), plan.essential);
        }
    }

    // `apt-get -s -o APT::Solver=internal dist-upgrade` on a Debian testing
    // machine where libavcodec-extra needs its library replaced and
    // gnome-shell-extension-prefs is held back.
    const INTERNAL: &str = "\
Remv libavcodec63 [7:9.0.2-4] [libavdevice63:amd64 ffmpeg:amd64 ]
Inst libavcodec-extra63 (7:9.0.2-4 Debian:testing [amd64])
Inst nano [9.2-1] (9.3-1 Debian:testing [amd64])
Inst firmware-qcom-dsp [0~20260916-2] (0~20261019-1 Debian:testing [all])
Inst libavcodec-extra [7:8.1.2-2+b3] (7:9.0.2-4 Debian:testing [amd64])
Conf libavcodec-extra63 (7:9.0.2-4 Debian:testing [amd64])
Conf nano (9.3-1 Debian:testing [amd64])
Conf firmware-qcom-dsp (0~20261019-1 Debian:testing [all])
Conf libavcodec-extra (7:9.0.2-4 Debian:testing [amd64])
";

    // The same machine with the 3.0 solver: both packages are held back.
    const SOLVER_3: &str = "\
Inst nano [9.2-1] (9.3-1 Debian:testing [amd64])
Inst firmware-qcom-dsp [0~20260916-2] (0~20261019-1 Debian:testing [all])
Conf nano (9.3-1 Debian:testing [amd64])
Conf firmware-qcom-dsp (0~20261019-1 Debian:testing [all])
";

    #[test]
    fn an_upgrade_has_the_installed_and_the_new_version() {
        let plan = parse_plan(INTERNAL);
        assert_eq!(plan.updates.len(), 3);
        assert!(plan.updates.contains(&("nano".into(), "9.2-1".into(), "9.3-1".into())));
        assert!(plan.updates.contains(&("libavcodec-extra".into(), "7:8.1.2-2+b3".into(), "7:9.0.2-4".into())));
    }

    #[test]
    fn a_package_that_comes_in_is_added_not_upgraded() {
        let plan = parse_plan(INTERNAL);
        assert_eq!(plan.added, vec![("libavcodec-extra63".to_string(), "7:9.0.2-4".to_string())]);
        assert!(!plan.updates.iter().any(|(name, _, _)| name == "libavcodec-extra63"));
    }

    #[test]
    fn a_package_that_goes_is_removed_with_its_version() {
        let plan = parse_plan(INTERNAL);
        assert_eq!(plan.removed, vec![("libavcodec63".to_string(), "7:9.0.2-4".to_string())]);
    }

    #[test]
    fn a_held_back_package_is_in_no_list() {
        for output in [INTERNAL, SOLVER_3] {
            let plan = parse_plan(output);
            assert!(!plan.updates.iter().any(|(name, _, _)| name == "gnome-shell-extension-prefs"));
            assert!(!plan.added.iter().any(|(name, _)| name == "gnome-shell-extension-prefs"));
            assert!(!plan.removed.iter().any(|(name, _)| name == "gnome-shell-extension-prefs"));
        }
        let plan = parse_plan(SOLVER_3);
        assert_eq!(plan.updates.len(), 2);
        assert!(!plan.updates.iter().any(|(name, _, _)| name == "libavcodec-extra"));
        assert!(plan.added.is_empty() && plan.removed.is_empty());
    }

    #[test]
    fn the_architecture_of_another_package_is_dropped_from_its_name() {
        let plan = parse_plan("Inst libc6:i386 [2.43-6] (2.43-7 Debian:testing [i386])\n");
        assert_eq!(plan.updates, vec![("libc6".to_string(), "2.43-6".to_string(), "2.43-7".to_string())]);
    }

    #[test]
    fn lines_that_are_not_part_of_the_plan_are_ignored() {
        let plan = parse_plan("NOTE: This is only a simulation!\nConf nano (9.3-1 Debian:testing [amd64])\n\n");
        assert!(plan.updates.is_empty() && plan.added.is_empty() && plan.removed.is_empty());
    }
}
