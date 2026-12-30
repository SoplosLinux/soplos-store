import { derived, writable, get } from "svelte/store";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { _ } from "svelte-i18n";
import { busy } from "./busy";
import { settings } from "./settings";
import { api, type RemovalPlan, type SourceKind } from "./api";
import { newProgress, track, logText, isBar, totalExpires, type JobProgress } from "./updateProgress";

export type JobAction =
  | "install"
  | "remove"
  | "update"
  | "install-file"
  | "refresh"
  | "check"
  | "autoremove"
  | "clean"
  | "unused"
  | "testing-on"
  | "testing-off";

export interface JobRequest {
  action: JobAction;
  /** "all" for a job over every installed source ("check"), "driver" for the Drivers page. */
  source: SourceKind | "all" | "driver";
  ids?: string[];
  scope?: "user" | "system";
  file?: string;
}

export interface Job {
  id: number;
  title: string;
  /** App the job belongs to, so its buttons can show it is busy. */
  key?: string;
  lines: string[];
  /** How far the job is, read from its output (see updateProgress.ts). */
  progress: JobProgress;
  status: "running" | "done" | "failed" | "cancelled";
}

interface JobDone {
  id: number;
  success: boolean;
  cancelled: boolean;
}

const MAX_LINES = 400;

export const jobs = writable<Job[]>([]);

/** How far the running job is, 0 to 1; null when nothing says it. */
export const jobFraction = derived(
  jobs,
  (list, set: (value: number | null) => void) => {
    const now = Date.now();
    const [last] = list
      .filter((j) => j.status === "running" && totalExpires(j.progress) > now)
      .sort((a, b) => b.progress.total!.at - a.progress.total!.at);
    set(last ? last.progress.total!.percent / 100 : null);
    if (!last) return;
    // Without news for a while, the percentage stops being true.
    const timer = setTimeout(() => set(null), totalExpires(last.progress) - now);
    return () => clearTimeout(timer);
  },
  null as number | null,
);

/** Adds lines to the log of a job, and reads from them how far it is. */
function addLines(progress: JobProgress, log: string[], lines: string[]): string[] {
  const next = [...log];
  for (const line of lines) {
    track(progress, line);
    const text = logText(line);
    if (!text) continue;
    if (isBar(text) && next.length && isBar(next[next.length - 1])) next[next.length - 1] = text;
    else next.push(text);
  }
  return next.slice(-MAX_LINES);
}

/** Installed state changed by jobs in this session, by "<appId>:<source>". */
export const overrides = writable<Record<string, boolean>>({});

/** A question dpkg asks while installing: a configuration file the user changed and the package changes too. */
export interface ConffileQuestion {
  job: number;
  /** Path of the file on this computer. */
  file: string;
}

/** The questions waiting for the user, in the order dpkg asked them: ConffileDialog shows the first. */
export const conffileQuestions = writable<ConffileQuestion[]>([]);

// What apt writes (it is the same in every language) when dpkg is about to ask:
//   pmconffile:/etc/adduser.conf:0.0000:'/etc/adduser.conf' '/etc/adduser.conf.dpkg-new' 1 1
const CONFFILE = /pmconffile:(.+?):\d+(?:\.\d+)?:'(.*?)' '(.*?)'/;

function askAboutConffiles(job: number, lines: string[]) {
  for (const line of lines) {
    const match = CONFFILE.exec(line);
    if (match) conffileQuestions.update((list) => [...list, { job, file: match[1] }]);
  }
}

/** Gives dpkg the answer of the user: keep the file of this computer, or install the new one. */
export function answerConffile(question: ConffileQuestion, keep: boolean) {
  conffileQuestions.update((list) => list.filter((q) => q !== question));
  void invoke("answer_conffile", { job: question.job, keep }).catch(() => {});
}

/** What the new version of a configuration file changes, as `diff -u` prints it. */
export const conffileDiff = (file: string) => invoke<string>("conffile_diff", { path: file });

const waiting = new Map<number, (ok: boolean) => void>();
// Output and results that arrive before start_job has returned the ID.
const earlyLines = new Map<number, string[]>();
const earlyDone = new Map<number, JobDone>();

let listening = false;

export async function initJobs() {
  if (listening) return;
  listening = true;
  await listen<{ id: number; lines: string[] }>("job-lines", ({ payload }) => {
    // Before anything else: dpkg waits for the answer, also when the job is not in the list yet.
    askAboutConffiles(payload.id, payload.lines);
    if (!get(jobs).some((j) => j.id === payload.id)) {
      earlyLines.set(payload.id, [...(earlyLines.get(payload.id) ?? []), ...payload.lines]);
      return;
    }
    jobs.update((list) => list.map((j) => (j.id === payload.id ? { ...j, lines: addLines(j.progress, j.lines, payload.lines) } : j)));
  });
  await listen<JobDone>("job-done", ({ payload }) => finish(payload));
}

function finish(done: JobDone) {
  // A job that ended has nobody to answer to.
  conffileQuestions.update((list) => list.filter((q) => q.job !== done.id));
  if (!get(jobs).some((j) => j.id === done.id)) {
    earlyDone.set(done.id, done);
    return;
  }
  const status = done.success ? "done" : done.cancelled ? "cancelled" : "failed";
  jobs.update((list) => list.map((j) => (j.id === done.id ? { ...j, status } : j)));
  busy.update((n) => n - 1);
  waiting.get(done.id)?.(done.success);
  waiting.delete(done.id);
}

/** Starts a job and resolves with true when it finished without errors. */
export async function runJob(title: string, request: JobRequest, key?: string): Promise<boolean> {
  let id: number;
  try {
    id = await invoke<number>("start_job", { request: { ...request, ids: request.ids ?? [] } });
  } catch (error) {
    jobs.update((list) => [...list.slice(-20), { id: -Date.now(), title, key, lines: [String(error)], progress: newProgress(), status: "failed" }]);
    return false;
  }
  busy.update((n) => n + 1);
  const early = earlyLines.get(id) ?? [];
  const progress = newProgress(request.source, request.ids?.length);
  const lines = addLines(progress, [], early);
  jobs.update((list) => [...list.slice(-20), { id, title, key, lines, progress, status: "running" }]);
  earlyLines.delete(id);
  return new Promise((resolve) => {
    waiting.set(id, resolve);
    const done = earlyDone.get(id);
    if (done) {
      earlyDone.delete(id);
      finish(done);
    }
  });
}

/**
 * Checks every installed source (Flatpak, Snap and APT) and refreshes apt's
 * package lists ("apt update", asks for the password), then reads Debian's
 * metadata again. Without the refresh a new kernel or update is not seen
 * until the user runs "sudo apt update" in a terminal.
 */
export async function refreshLists(): Promise<boolean> {
  const ok = await runJob(get(_)("updates.refreshing"), { action: "check", source: "all" }, "refresh-lists");
  // Debian's metadata is read again in the background: the page does not
  // wait for it, it only needs it for the names of apps it has not seen.
  if (ok) void invoke("reload_apt");
  return ok;
}

/** Pending question shown by ScopeDialog: the app name and the answer callback. */
export const scopeQuestion = writable<{ name: string; answer: (scope: "user" | "system" | null) => void } | null>(null);

/**
 * Flatpak install scope. When Flathub is set up in one installation only there
 * is nothing to choose; with both (or none) it is the one chosen in Settings,
 * asking when it is set to "ask".
 */
export async function chooseScope(name: string): Promise<"user" | "system" | null> {
  const status = await api.sources().catch(() => null);
  const flathub = status?.flathub;
  if (flathub === "user" || flathub === "system") return flathub;
  const preferred = get(settings).flatpakScope;
  if (preferred !== "ask") return preferred;
  return new Promise((resolve) => {
    scopeQuestion.set({
      name,
      answer: (scope) => {
        scopeQuestion.set(null);
        resolve(scope);
      },
    });
  });
}

/** Pending question shown by RemoveDialog: what would go, and the answer callback. */
export const removeQuestion = writable<{ name: string; plan: RemovalPlan; answer: (yes: boolean) => void } | null>(null);

/**
 * Before removing a package from APT: whether to go on. It asks only when
 * other packages would go with it, and refuses what the system needs.
 */
export async function confirmRemoval(name: string, packages: string[]): Promise<boolean> {
  const plan = await api.removalPlan(packages).catch(() => null);
  // Without a plan apt cannot remove it either, and the job says why.
  if (!plan || (!plan.essential && plan.also.length === 0)) return true;
  return new Promise((resolve) => {
    removeQuestion.set({
      name,
      plan,
      answer: (yes) => {
        removeQuestion.set(null);
        resolve(yes && !plan.essential);
      },
    });
  });
}
