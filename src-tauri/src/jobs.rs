// Install, remove and update jobs. Each job is a short list of commands
// run one after another; their output is sent to the window in small groups
// of lines ("job-lines") and the result at the end ("job-done"). Only one job runs
// at a time, because apt cannot run twice at once.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};

use crate::{appimage_update, apt, catalog, checker, flatpak, fwupd, i18n, nvidia, settings, validate, vendor};

const FLATHUB_REPO: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";

/// pkexec exit codes for a dismissed or refused password dialog.
const PKEXEC_CANCELLED: [i32; 2] = [126, 127];

/// `timeout` exit codes: it stopped the command (124) or had to kill it (137).
const TIMED_OUT: [i32; 2] = [124, 137];

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Standard input of the APT step of each running job. dpkg reads from it the
/// answer to its question about a configuration file that the user changed and
/// the package changes too; the window asks the user and `answer_conffile`
/// writes the answer here. With no input at all (the old /dev/null) dpkg fails
/// on that question and the whole update stops.
static ANSWERS: Mutex<Vec<(u64, ChildStdin)>> = Mutex::new(Vec::new());

/// The privileged actions in which dpkg can ask about a configuration file.
const ASKING_ACTIONS: [&str; 5] = ["apt-install", "apt-remove", "apt-upgrade", "apt-install-file", "apt-autoremove"];

/// Whether a step runs apt as root, so that the user can be asked. The other
/// steps (Flatpak, firmware, drivers) keep a closed input: they have no status
/// lines that say what is asked, and an unanswered question would stop them
/// instead of making them fail.
fn can_ask(command: &[String]) -> bool {
    command.first().is_some_and(|program| program == "pkexec") && command.iter().any(|part| ASKING_ACTIONS.contains(&part.as_str()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRequest {
    /// install, remove, update, install-file, refresh, autoremove, clean or unused.
    pub action: String,
    /// apt, flatpak, snap or firmware.
    pub source: String,
    #[serde(default)]
    pub ids: Vec<String>,
    /// Flatpak only: "user" or "system".
    pub scope: Option<String>,
    /// install-file only: path of the package file.
    pub file: Option<String>,
}

/// Lines are sent together, at most ten times a second: apt can write
/// hundreds of them in one, and the window drew itself again for each.
const SEND_EVERY: Duration = Duration::from_millis(100);

#[derive(Serialize, Clone)]
struct JobLines {
    id: u64,
    lines: Vec<String>,
}

/// Where a job writes its lines.
#[derive(Clone)]
struct Output(Sender<String>);

impl Output {
    fn say(&self, line: impl Into<String>) {
        let _ = self.0.send(line.into());
    }
}

/// Groups the lines of a job until it has no more to say.
fn collect(lines: Receiver<String>, mut send: impl FnMut(Vec<String>)) {
    while let Ok(first) = lines.recv() {
        let mut group = vec![first];
        let until = Instant::now() + SEND_EVERY;
        let ended = loop {
            match lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(line) => group.push(line),
                Err(RecvTimeoutError::Timeout) => break false,
                Err(RecvTimeoutError::Disconnected) => break true,
            }
        };
        send(group);
        if ended {
            break;
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct JobDone {
    id: u64,
    success: bool,
    cancelled: bool,
}

#[tauri::command(async)]
pub fn start_job(app: AppHandle, request: JobRequest) -> Result<u64, String> {
    let steps = plan(&request)?;
    let is_check = request.action == "check";
    let refreshes_lists = (request.source == "apt" && request.action == "refresh") || is_check;
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        let (sender, receiver) = channel();
        let out = Output(sender);
        let window = app.clone();
        let collector = std::thread::spawn(move || {
            collect(receiver, |lines| {
                let _ = window.emit("job-lines", JobLines { id, lines });
            })
        });
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let mut success = true;
        let mut cancelled = false;
        let mut total = 0;
        for step in &steps {
            // Two markers in front of a command: "?" lets the job go on if
            // it fails, "#echo" only prints a line (a heading in the log).
            let (tolerant, command) = match step.split_first() {
                Some((first, rest)) if first == "?" => (true, rest),
                _ => (false, &step[..]),
            };
            if command[0] == "#echo" {
                out.say(&command[1]);
                continue;
            }
            if command[0] == "#scan" {
                total = scan_step(&out);
                continue;
            }
            if command[0] == "#appimage-update" {
                let mut say = |line: String| out.say(line);
                if let Err(error) = appimage_update::apply(&command[1], &mut say) {
                    say(error);
                    success = false;
                    break;
                }
                continue;
            }
            match run_step(&out, command, can_ask(command).then_some(id)) {
                Ok(0) => {}
                Ok(code) => {
                    // `timeout` ends with 124 when it stopped the command, or
                    // 137 when it had to kill it; say so, because the command
                    // itself writes nothing when it is cut off.
                    if command[0] == "timeout" && TIMED_OUT.contains(&code) {
                        out.say(i18n::t("checklog.timedOut"));
                    }
                    if !tolerant {
                        success = false;
                        cancelled = command[0] == "pkexec" && PKEXEC_CANCELLED.contains(&code);
                        break;
                    }
                }
                Err(error) => {
                    out.say(error);
                    if !tolerant {
                        success = false;
                        break;
                    }
                }
            }
        }
        apt::invalidate_installed();
        if success && refreshes_lists {
            apt::mark_refreshed();
        }
        // Closing line of a check: the total, so the log ends on a result.
        if success && is_check {
            out.say(if total == 0 { i18n::t("checklog.doneNone") } else { i18n::t_n("checklog.doneSome", total) });
        }
        // Every line reaches the window before the result does.
        drop(out);
        let _ = collector.join();
        let _ = app.emit("job-done", JobDone { id, success, cancelled });
    });
    Ok(id)
}

fn privileged(action: &str, args: &[String]) -> Result<Vec<String>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = vec!["pkexec".to_string(), exe.to_string_lossy().into_owned(), "--privileged".into()];
    // pkexec starts the helper with a clean environment, so the language
    // of the app (and the locale that has its translations) go as options.
    command.push(format!("--lang={}", i18n::current()));
    if let Ok(locale) = std::env::var("LANG") {
        if locale.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-')) && !locale.is_empty() {
            command.push(format!("--locale={locale}"));
        }
    }
    command.push(action.into());
    command.extend(args.iter().cloned());
    Ok(command)
}

fn privileged_refresh() -> Result<Vec<String>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = vec!["pkexec".to_string(), exe.to_string_lossy().into_owned(), "--privileged-refresh".into()];
    command.push(format!("--lang={}", i18n::current()));
    if let Ok(locale) = std::env::var("LANG") {
        if locale.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-')) && !locale.is_empty() {
            command.push(format!("--locale={locale}"));
        }
    }
    Ok(command)
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn scope_flag(request: &JobRequest) -> Result<String, String> {
    match request.scope.as_deref() {
        Some("user") | None => Ok("--user".into()),
        Some("system") => Ok("--system".into()),
        Some(other) => Err(format!("unknown Flatpak scope: {other}")),
    }
}

/// Adds the Flathub remote to the chosen installation when it is missing.
fn flathub_step(scope: &str) -> Option<Vec<String>> {
    (!flatpak::has_flathub(scope)).then(|| strings(&["flatpak", "remote-add", scope, "--if-not-exists", "flathub", FLATHUB_REPO]))
}

/// Turns a request into the commands to run, refusing anything invalid.
///
/// Flatpak runs with `-y` and without `--noninteractive`: that option hides
/// how far it is and also forbids the password dialog of the system.
fn plan(request: &JobRequest) -> Result<Vec<Vec<String>>, String> {
    let ids = &request.ids;
    let file = request.file.clone().unwrap_or_default();
    let need_ids = |check: fn(&str) -> bool| -> Result<(), String> {
        if ids.is_empty() || !ids.iter().all(|id| check(id)) {
            Err("invalid package names".into())
        } else {
            Ok(())
        }
    };
    let steps = match (request.source.as_str(), request.action.as_str()) {
        ("apt", "install") => {
            need_ids(validate::apt_package)?;
            vec![privileged("apt-install", ids)?]
        }
        ("apt", "remove") => {
            need_ids(validate::apt_package)?;
            vec![privileged("apt-remove", ids)?]
        }
        ("apt", "update") => {
            need_ids(validate::apt_package)?;
            vec![privileged("apt-upgrade", ids)?]
        }
        ("apt", "install-file") if validate::package_file(&file, &["deb"]) => vec![privileged("apt-install-file", &[file])?],
        // Drivers: the branch or package is checked here against the closed
        // lists of nvidia.rs, and the helper that runs as root checks it again.
        ("driver", "install") => {
            let [id] = ids.as_slice() else {
                return Err("one driver at a time".into());
            };
            if nvidia::CUDA_BRANCHES.contains(&id.as_str()) {
                vec![privileged("nvidia-install-cuda", ids)?]
            } else if nvidia::REPO_PACKAGES.contains(&id.as_str()) {
                vec![privileged("nvidia-install-repo", ids)?]
            } else if vendor::is_item(id) {
                vec![privileged("vendor-install", ids)?]
            } else {
                return Err(format!("unknown driver: {id}"));
            }
        }
        ("driver", "remove") => vec![privileged("nvidia-remove", &[])?],
        ("apt", "refresh") => vec![privileged_refresh()?],
        ("apt", "autoremove") => vec![privileged("apt-autoremove", &[])?],
        ("apt", "clean") => vec![privileged("apt-clean", &[])?],

        ("flatpak", "install") => {
            need_ids(validate::flatpak_id)?;
            let scope = scope_flag(request)?;
            let mut install = strings(&["flatpak", "install", &scope, "-y", "flathub"]);
            install.extend(ids.iter().cloned());
            flathub_step(&scope).into_iter().chain(std::iter::once(install)).collect()
        }
        ("flatpak", "remove") => {
            need_ids(validate::flatpak_id)?;
            let installed = flatpak::installed();
            ids.iter()
                .map(|id| {
                    // Removed from whichever installation it is in.
                    let scope = installed.iter().find(|a| &a.id == id).map(|a| a.scope.as_str()).unwrap_or("user");
                    strings(&["flatpak", "uninstall", &format!("--{scope}"), "-y", id])
                })
                .collect()
        }
        ("flatpak", "update") => {
            need_ids(validate::flatpak_id)?;
            // Each app is updated in the installation it lives in; runtimes
            // and anything not found among the apps are left to flatpak.
            let installed = flatpak::installed();
            let mut groups: Vec<(&str, Vec<String>)> = vec![("--user", Vec::new()), ("--system", Vec::new()), ("", Vec::new())];
            for id in ids {
                let slot = match installed.iter().find(|a| &a.id == id).map(|a| a.scope.as_str()) {
                    Some("user") => 0,
                    Some("system") => 1,
                    _ => 2,
                };
                groups[slot].1.push(id.clone());
            }
            groups
                .into_iter()
                .filter(|(_, group)| !group.is_empty())
                .map(|(flag, group)| {
                    let mut update = strings(&["flatpak", "update", "-y"]);
                    if !flag.is_empty() {
                        update.push(flag.to_string());
                    }
                    update.extend(group);
                    update
                })
                .collect()
        }
        ("flatpak", "install-file") if validate::package_file(&file, &["flatpak", "flatpakref"]) => {
            let scope = scope_flag(request)?;
            let kind = if file.to_lowercase().ends_with(".flatpakref") { "--from" } else { "--bundle" };
            // Bundles take their runtime from Flathub.
            let install = strings(&["flatpak", "install", &scope, "-y", kind, &file]);
            flathub_step(&scope).into_iter().chain(std::iter::once(install)).collect()
        }
        ("flatpak", "unused") => vec![
            strings(&["flatpak", "uninstall", "--user", "--unused", "-y"]),
            strings(&["flatpak", "uninstall", "--system", "--unused", "-y"]),
        ],

        ("snap", "install") => {
            need_ids(validate::snap_name)?;
            ids.iter().map(|id| strings(&["snap", "install", id])).collect()
        }
        ("snap", "remove") => {
            need_ids(validate::snap_name)?;
            ids.iter().map(|id| strings(&["snap", "remove", id])).collect()
        }
        ("snap", "update") => {
            need_ids(validate::snap_name)?;
            let mut refresh = strings(&["snap", "refresh"]);
            refresh.extend(ids.iter().cloned());
            vec![refresh]
        }
        // A local .snap file is not signed by the store, hence --dangerous.
        ("snap", "install-file") if validate::package_file(&file, &["snap"]) => vec![strings(&["snap", "install", "--dangerous", &file])],

        ("appimage", "remove") => {
            for id in ids {
                let _ = crate::appimage::remove(id);
            }
            vec![vec!["#echo".to_string(), "OK".to_string()]]
        }
        // The download runs inside the job, so the plan only names the files.
        ("appimage", "update") => {
            need_ids(validate::appimage_file)?;
            ids.iter().map(|id| strings(&["#appimage-update", id])).collect()
        }
        ("appimage", "install-file") => {
            crate::appimage::install_file(std::path::Path::new(&file))?;
            vec![vec!["#echo".to_string(), "OK".to_string()]]
        }

        // Firmware goes through fwupd, which asks for authorization itself.
        ("firmware", "update") => {
            need_ids(validate::fwupd_device_id)?;
            // The limit is long because the download and the writing to the
            // device can take minutes; it is only there so an unreachable
            // LVFS cannot hold the job for good.
            ids.iter().map(|id| strings(&["timeout", "--kill-after=30", "1800", "fwupdmgr", "update", id, "-y", "--no-reboot-check"])).collect()
        }
        ("firmware", "testing-on") => vec![strings(&["fwupdmgr", "enable-remote", "lvfs-testing", "-y"]), firmware_refresh(true)],
        ("firmware", "testing-off") => vec![strings(&["fwupdmgr", "disable-remote", "lvfs-testing", "-y"])],

        // "Check now", in three steps: refresh apt's package lists (asks for
        // the password), refresh the firmware metadata, and look in every
        // source once ("#scan"). The scan stores its result, which is what
        // the Updates page and the tray notifier read when the job ends, so
        // nothing is asked a second time.
        ("all", "check") => {
            let heading = |key: &str| vec!["#echo".to_string(), i18n::t(key)];
            let mut steps: Vec<Vec<String>> = vec![heading("checklog.apt"), privileged_refresh()?];
            // Firmware is left out entirely when it is turned off in Settings.
            if fwupd::available() && settings::firmware_enabled() {
                steps.push(heading("checklog.firmware"));
                let mut refresh = firmware_refresh(false);
                refresh.insert(0, "?".into());
                steps.push(refresh);
            }
            steps.push(strings(&["#scan"]));
            steps
        }

        (source, action) => return Err(format!("unsupported job: {action} from {source}")),
    };
    Ok(steps)
}

/// Refreshes the LVFS firmware metadata. It goes through `timeout` because
/// fwupdmgr waits as long as the server takes to answer, and when the LVFS
/// is down that would hold up the whole job for good.
///
/// With `force` the metadata is downloaded again even when it is up to date;
/// the check does not need that, only turning on the testing channel does.
fn firmware_refresh(force: bool) -> Vec<String> {
    let mut command = strings(&["timeout", "--kill-after=10", "120", "fwupdmgr", "refresh"]);
    if force {
        command.push("--force".into());
    }
    command
}

/// The check itself: every source is asked once, all at the same time. The
/// log gets a block per source (the updates it found, then the count and how
/// long the source took to answer) and the result is stored for the page and
/// the tray notifier. Returns how many updates there are.
fn scan_step(out: &Output) -> usize {
    let say = |line: String| out.say(line);
    apt::invalidate_installed();
    let mut all = Vec::new();
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for source in catalog::scan() {
        for item in &source.items {
            say(format!("  {}  {} -> {}", item.name, item.from, item.to));
        }
        let result = if source.items.is_empty() { i18n::t("checklog.none") } else { i18n::t_n("checklog.found", source.items.len()) };
        say(format!("{}: {result} ({:.1} s)", source.label, source.took.as_secs_f32()));
        all.extend(source.items);
        added.extend(source.added);
        removed.extend(source.removed);
    }
    // AppImages without a version or an address are not looked at; they
    // are filled in by hand in AppImage Manager.
    let skipped = appimage_update::without_data();
    if skipped > 0 {
        say(i18n::t_n("checklog.appimageHint", skipped));
    }
    let total = all.len();
    checker::save_with_plan(all, added, removed);
    total
}

/// Runs one command and sends its output to the window; returns its exit code.
///
/// `asking` is the job when the user can answer what the command asks (see
/// `can_ask`): its input stays open and is kept in `ANSWERS` until it ends.
fn run_step(out: &Output, command: &[String], asking: Option<u64>) -> Result<i32, String> {
    let mut child = Command::new(&command[0])
        .args(&command[1..])
        // Output in the language of the app (when the system has its
        // translations), English otherwise.
        .env("LANGUAGE", format!("{}:en", i18n::current()))
        .stdin(if asking.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{}: {e}", command[0]))?;

    if let (Some(job), Some(input)) = (asking, child.stdin.take()) {
        ANSWERS.lock().unwrap_or_else(|e| e.into_inner()).push((job, input));
    }
    let stderr = child.stderr.take();
    let stderr_out = out.clone();
    let stderr_reader = std::thread::spawn(move || {
        if let Some(stream) = stderr {
            forward(&stderr_out, stream);
        }
    });
    if let Some(stream) = child.stdout.take() {
        forward(out, stream);
    }
    let _ = stderr_reader.join();
    let waited = child.wait();
    // The step is over: its input closes, whatever the way it ended.
    if let Some(job) = asking {
        ANSWERS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(id, _)| *id != job);
    }
    let status = waited.map_err(|e| e.to_string())?;
    Ok(status.code().unwrap_or(1))
}

/// The answer of the user to the question dpkg asked about a configuration
/// file: keep the one of this computer ("N") or install the new one ("Y").
/// The questions arrive one at a time and in order, and so do the answers.
#[tauri::command]
pub fn answer_conffile(job: u64, keep: bool) -> Result<(), String> {
    let mut answers = ANSWERS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((_, input)) = answers.iter_mut().find(|(id, _)| *id == job) else {
        return Err("The update is not waiting for an answer".into());
    };
    input.write_all(if keep { b"N\n" } else { b"Y\n" }).and_then(|_| input.flush()).map_err(|e| e.to_string())
}

/// The new version dpkg left beside a configuration file, as long as the file is one of /etc.
fn conffile_new_path(path: &str) -> Result<String, String> {
    use std::path::{Component, Path};
    let valid = path.starts_with("/etc/")
        && !path.contains('\0')
        && Path::new(path).components().all(|part| matches!(part, Component::RootDir | Component::Normal(_)));
    if !valid {
        return Err(format!("Not a configuration file: {path}"));
    }
    let new = format!("{path}.dpkg-new");
    if Path::new(&new).is_file() {
        Ok(new)
    } else {
        Err(format!("There is no new version beside {path}"))
    }
}

/// What the new version of a configuration file changes (`diff -u`), for the
/// window to show before the user decides. Empty when they do not differ.
#[tauri::command(async)]
pub fn conffile_diff(path: String) -> Result<String, String> {
    const MAX: usize = 64 * 1024;
    let new = conffile_new_path(&path)?;
    let output = Command::new("diff").args(["-u", "--"]).arg(&path).arg(&new).env("LC_ALL", "C").output().map_err(|e| format!("diff: {e}"))?;
    // diff ends with 0 when they are the same, 1 when they differ and 2 when it cannot read them.
    match output.status.code() {
        Some(0) | Some(1) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut end = text.len().min(MAX);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            Ok(text[..end].to_string())
        }
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_string()),
    }
}

/// Sends a stream to the window line by line; apt and flatpak redraw
/// their progress with carriage returns, so those split lines too.
fn forward(out: &Output, stream: impl Read) {
    let mut reader = BufReader::new(stream);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buffer);
                if let Some(line) = text.split('\r').map(str::trim).filter(|l| !l.is_empty()).last() {
                    out.say(line);
                }
            }
        }
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn lines_arrive_together_complete_and_in_order() {
        let (sender, receiver) = channel();
        let out = Output(sender);
        let writer = std::thread::spawn(move || {
            for n in 0..5000 {
                out.say(n.to_string());
            }
        });
        let mut groups = Vec::new();
        collect(receiver, |lines| groups.push(lines));
        writer.join().unwrap();
        assert!(groups.len() < 50, "{} groups", groups.len());
        let all: Vec<String> = groups.concat();
        assert_eq!(all, (0..5000).map(|n| n.to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn a_line_does_not_wait_for_the_next_one() {
        let (sender, receiver) = channel();
        let (seen, saw) = channel();
        std::thread::spawn(move || collect(receiver, |lines| seen.send(lines).unwrap()));
        sender.send("one".to_string()).unwrap();
        assert_eq!(saw.recv_timeout(Duration::from_secs(2)).unwrap(), ["one"]);
    }

    #[test]
    fn a_program_gives_its_lines_and_its_code() {
        let (sender, receiver) = channel();
        let command = strings(&["sh", "-c", "printf 'a 1%%\\ra 2%%\\nb\\n'; exit 3"]);
        assert_eq!(run_step(&Output(sender), &command, None), Ok(3));
        assert_eq!(receiver.iter().collect::<Vec<_>>(), ["a 2%", "b"]);
    }

    #[test]
    fn a_step_that_asks_gets_the_answer_of_the_user() {
        let job = 987_654;
        let (sender, receiver) = channel();
        let command = strings(&["sh", "-c", "echo question; read answer; echo \"got $answer\""]);
        let step = std::thread::spawn(move || run_step(&Output(sender), &command, Some(job)));
        // The answer can only be given once the step is waiting for it.
        while answer_conffile(job, true).is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(step.join().unwrap(), Ok(0));
        assert_eq!(receiver.iter().collect::<Vec<_>>(), ["question", "got N"]);
        assert!(answer_conffile(job, true).is_err(), "the input closes with the step");
    }

    #[test]
    fn a_step_that_does_not_ask_has_no_input() {
        let (sender, receiver) = channel();
        let command = strings(&["sh", "-c", "read answer || echo closed"]);
        assert_eq!(run_step(&Output(sender), &command, None), Ok(0));
        assert_eq!(receiver.iter().collect::<Vec<_>>(), ["closed"]);
    }

    #[test]
    fn only_apt_steps_as_root_can_ask() {
        assert!(can_ask(&strings(&["pkexec", "/usr/bin/soplos-store", "--privileged", "apt-upgrade", "nano"])));
        assert!(can_ask(&strings(&["pkexec", "/usr/bin/soplos-store", "--privileged", "apt-install-file", "/tmp/a.deb"])));
        assert!(!can_ask(&strings(&["pkexec", "/usr/bin/soplos-store", "--privileged", "nvidia-remove"])));
        assert!(!can_ask(&strings(&["pkexec", "/usr/bin/soplos-store", "--privileged-refresh"])));
        assert!(!can_ask(&strings(&["flatpak", "update", "-y", "apt-upgrade"])));
    }

    #[test]
    fn only_configuration_files_of_etc_can_be_compared() {
        assert!(conffile_new_path("/home/user/file").is_err());
        assert!(conffile_new_path("/etc/../root/file").is_err());
        assert!(conffile_new_path("/etc/definitely-not-a-real-conffile-of-soplos").is_err());
    }
}

#[cfg(test)]
mod driver_tests {
    use super::*;

    fn request(action: &str, ids: &[&str]) -> JobRequest {
        JobRequest { action: action.into(), source: "driver".into(), ids: ids.iter().map(|s| s.to_string()).collect(), scope: None, file: None }
    }

    fn mentions(steps: &[Vec<String>], word: &str) -> bool {
        steps.iter().flatten().any(|part| part == word)
    }

    #[test]
    fn a_listed_branch_becomes_the_matching_privileged_action() {
        assert!(mentions(&plan(&request("install", &["620"])).unwrap(), "nvidia-install-cuda"));
        assert!(mentions(&plan(&request("install", &["nvidia-driver"])).unwrap(), "nvidia-install-repo"));
        assert!(mentions(&plan(&request("remove", &[])).unwrap(), "nvidia-remove"));
        assert!(mentions(&plan(&request("install", &["oneapi-mkl"])).unwrap(), "vendor-install"));
    }

    #[test]
    fn anything_not_in_the_closed_lists_is_refused() {
        assert!(plan(&request("install", &["999"])).is_err());
        assert!(plan(&request("install", &["620; reboot"])).is_err());
        assert!(plan(&request("install", &["bash"])).is_err());
        assert!(plan(&request("install", &[])).is_err());
        assert!(plan(&request("install", &["580", "620"])).is_err(), "one driver at a time");
    }
}
