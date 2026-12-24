// What a running job says about how far it is, read from its output line by
// line. The Updates page shows it on the button of each app, as a line along
// its lower edge.
//
// For apt it is exact for each package, from the status lines apt writes when
// it is started with APT::Status-Fd (they are the same in every language):
//   dlstatus:2:78.1:...   the file being downloaded now (2) and the
//                         percentage of the whole download
//   pmstatus:nano:22.2:.. a step dpkg took on a package and the percentage of
//                         the whole run; for one package the steps are counted
// The other tools print no status lines: Flatpak ends its lines with the
// percentage ("Installing 2/5… 45%  1.2 MB/s"), the download of an AppImage
// says it too, firmware prints one for the phase it is in and Snap prints none.
//
// The bar at the bottom of the window shows how far the whole job is
// (jobFraction). When nothing says it, the bar only moves.

export type JobPhase = "waiting" | "downloading" | "installing";

export interface JobProgress {
  phase: JobPhase;
  /** apt: the file being downloaded now, 0 before the first. */
  file: number;
  /** apt: the file each package comes in, from the download lines. */
  fileOf: Map<string, number>;
  /** apt: whether dpkg has started, which is when every download is over. */
  installing: boolean;
  /** apt: steps dpkg has reported for each package. */
  steps: Map<string, number>;
  /** Last percentage printed by the tool, if any (firmware: within its current phase). */
  percent: number | null;
  source: string;
  /** How many packages or apps the job was asked for. */
  count: number;
  /** The whole job, 0 to 100, with the step that said it and when. */
  total: { step: Step; percent: number; at: number } | null;
  /** apt: whether it had to download, which is then the first half. */
  downloaded: boolean;
  /** AppImage: the ones already downloaded, and the percentage of this one. */
  finished: number;
  current: number;
}

type Step = "download" | "install" | "flatpak" | "appimage";

export const newProgress = (source = "", count = 1): JobProgress => ({
  source,
  count,
  total: null,
  downloaded: false,
  finished: 0,
  current: 0,
  phase: "waiting",
  file: 0,
  fileOf: new Map(),
  installing: false,
  steps: new Map(),
  percent: null,
});

/** Steps dpkg reports for one package: prepare, unpack, install, prepare to configure, configure, installed. */
const INSTALL_STEPS = 6;
/** The download of a package counts two steps: it starts and it ends. */
const DOWNLOAD_STEPS = 2;

// dpkg may have left a line without its end just before them.
const DOWNLOAD_STATUS = /dlstatus:(\d+):(\d+(?:\.\d+)?):/;
const INSTALL_STATUS = /pmstatus:([^:]+)(?::[a-z0-9-]+)?:(\d+(?:\.\d+)?):/;
const ANY_STATUS = /(?:dlstatus|pmstatus|pmerror|pmconffile):/;
// The percentage closes the line, alone or with the speed after it. "2/5" are
// the pieces of the same job. "(Reading database ... 45%" is dpkg's.
const FLATPAK_BAR = /^(?!\()([^%]*?)(?:…|\.\.\.)[^%]*?(\d{1,3})\s?%(?:\s.*\/s.*)?$/;
const PIECES = /(\d+)\/(\d+)/;
const APPIMAGE_BAR = / {2}(\d{1,3})%$/;
// "Get:1 http://deb.debian.org/debian forky/main amd64 nano amd64 9.3-1 [707 kB]":
// only the first word is translated.
const FETCHED = /^\S+:(\d+) \S+ \S+ \S+ (\S+) \S+ \S+ \[/;
const PERCENT = /(\d{1,3})\s?%/g;
const DOWNLOADING = /download|fetch|pulling/i;
const INSTALLING = /install|updat|unpack|apply|applying|refresh|upgrad|deploy|commit|writing|verif|decompress/i;

/** What the log shows of a line: apt's status lines are not part of its output, only the text before them is. */
export function logText(line: string): string {
  const status = ANY_STATUS.exec(line);
  return status ? line.slice(0, status.index).trimEnd() : line;
}

/** A line that only redraws a progress: in the log it takes the place of the one before. */
export const isBar = (line: string): boolean => FLATPAK_BAR.test(line);

// A step that ended leaves its 100 % for this long. After that the job is busy
// with something that gives no percentage.
const FINISHED_FOR = 2000;
// The same without a new percentage: apt ends before 100 and says nothing while
// a package builds its module. An AppImage says it every 10 %, so it can take longer.
const SILENT_FOR = 10_000;
const APPIMAGE_SILENT_FOR = 60_000;

/** Until when the percentage of the job is worth showing. */
export function totalExpires(progress: JobProgress): number {
  if (!progress.total) return 0;
  const { step, percent, at } = progress.total;
  return at + (percent >= 99 ? FINISHED_FOR : step === "appimage" ? APPIMAGE_SILENT_FOR : SILENT_FOR);
}

function setTotal(progress: JobProgress, step: Step, value: number, now: number) {
  let percent = Math.min(100, Math.max(0, value));
  const before = progress.total;
  if (before && before.step === step) {
    if (step === "install" && percent + 20 < before.percent) {
      // Another apt command that did not need to download.
      progress.downloaded = false;
    } else if (percent < before.percent && percent + 20 >= before.percent) {
      // The same step: apt finds more to download, the bar stays.
      percent = before.percent;
    }
  }
  progress.total = { step, percent, at: now };
}

/** Takes one more line of output into the progress of its job. */
export function track(progress: JobProgress, line: string, now = Date.now()): void {
  const download = DOWNLOAD_STATUS.exec(line);
  if (download) {
    progress.file = Number(download[1]);
    // The download is the first half and dpkg the second. Without a download
    // (removing, a local file) dpkg is the whole bar.
    progress.downloaded = true;
    setTotal(progress, "download", Number(download[2]) / 2, now);
    progress.phase = "downloading";
    return;
  }
  const install = INSTALL_STATUS.exec(line);
  if (install) {
    progress.installing = true;
    progress.phase = "installing";
    const done = Number(install[2]);
    setTotal(progress, "install", progress.downloaded ? 50 + done / 2 : done, now);
    if (install[1] !== "dpkg-exec") progress.steps.set(install[1], (progress.steps.get(install[1]) ?? 0) + 1);
    return;
  }
  const fetched = FETCHED.exec(line);
  if (fetched) {
    progress.fileOf.set(fetched[2], Number(fetched[1]));
    return;
  }
  if (progress.source === "flatpak") {
    const bar = FLATPAK_BAR.exec(line);
    if (bar) {
      const pieces = PIECES.exec(bar[1]);
      const [i, n] = pieces ? [Number(pieces[1]), Number(pieces[2])] : [1, 1];
      const percent = Number(bar[2]);
      setTotal(progress, "flatpak", i >= 1 && n >= i ? ((i - 1) * 100 + percent) / n : percent, now);
    }
  } else if (progress.source === "appimage") {
    const bar = APPIMAGE_BAR.exec(line);
    if (bar) {
      const percent = Number(bar[1]);
      // Going back means that the next one started.
      if (percent <= progress.current) progress.finished++;
      progress.current = percent;
      setTotal(progress, "appimage", (progress.finished * 100 + percent) / Math.max(progress.count, 1), now);
    }
  }
  const percents = [...line.matchAll(PERCENT)].map((m) => Number(m[1])).filter((n) => n <= 100);
  if (percents.length) progress.percent = percents[percents.length - 1];
  if (DOWNLOADING.test(line)) progress.phase = "downloading";
  else if (INSTALLING.test(line)) progress.phase = "installing";
  else if (progress.phase === "waiting") progress.phase = "downloading";
}

export interface RowProgress {
  /** "queued" waits for the job before it; "done" has finished and is waiting for the list to be read again. */
  phase: JobPhase | "queued" | "done";
  /** 0 to 1, or null when the tool does not say how far it is: then there is no line, only the stage. */
  fraction: number | null;
}

/**
 * Where one app is, given the job that updates it. `group` is how many apps
 * of the same source the job updates (1 when it is the app alone).
 */
export function rowProgress(progress: JobProgress, source: string, id: string, group: number): RowProgress {
  if (source === "apt") {
    const steps = Math.min(progress.steps.get(id) ?? 0, INSTALL_STEPS);
    const file = progress.fileOf.get(id);
    // 0 not started, 1 downloading, 2 downloaded. Once dpkg starts every
    // download is over, and when nothing had to be downloaded it never began.
    const downloaded = progress.installing || (file !== undefined && file < progress.file);
    const download = downloaded ? 2 : file !== undefined && file === progress.file ? 1 : 0;
    const phase: JobPhase = steps > 0 ? "installing" : progress.installing ? "waiting" : download > 0 ? "downloading" : "waiting";
    return { phase, fraction: (download + steps) / (DOWNLOAD_STEPS + INSTALL_STEPS) };
  }
  // Flatpak counts the runtimes the app needs too, so its line is the whole job's.
  if (source === "flatpak") {
    return { phase: progress.phase, fraction: group === 1 && progress.total ? progress.total.percent / 100 : null };
  }
  // One percentage cannot stand for several apps, so with more than one the
  // button only says the stage.
  if (group === 1 && progress.percent !== null) return { phase: progress.phase, fraction: progress.percent / 100 };
  return { phase: progress.phase, fraction: null };
}
