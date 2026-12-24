import { derived, get, writable } from "svelte/store";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";

export type Theme = "light" | "dark";
/** What the user chose: a theme, or "auto" to follow the desktop. */
export type ThemeChoice = "auto" | Theme;

const STORAGE_KEY = "soplos-store-theme-choice";

function readStoredChoice(): ThemeChoice {
  try {
    const value = localStorage.getItem(STORAGE_KEY);
    return value === "light" || value === "dark" ? value : "auto";
  } catch {
    return "auto";
  }
}

function store(value: ThemeChoice) {
  try {
    localStorage.setItem(STORAGE_KEY, value);
  } catch {
    // Storage unavailable: the choice still applies for this session.
  }
}

// The saved value is read before the store exists, so the first
// subscription call cannot overwrite it with the default.
export const themeChoice = writable<ThemeChoice>(readStoredChoice());
themeChoice.subscribe(store);

// The theme of the desktop, until it is known the dark one the app always had.
const systemTheme = writable<Theme>("dark");

/** The theme in use: the chosen one, or the desktop's when the choice is "auto". */
export const theme = derived([themeChoice, systemTheme], ([choice, system]): Theme => (choice === "auto" ? system : choice));
theme.subscribe((value) => document.documentElement.classList.toggle("light", value === "light"));

async function readSystemTheme() {
  try {
    const found = await invoke<string | null>("get_system_theme");
    if (found === "light" || found === "dark") systemTheme.set(found);
  } catch {
    // Not asked yet or no answer: the last known theme stays.
  }
}

let following = false;

/**
 * Starts following the desktop; call once. The desktop is asked now, when it
 * says that its theme changed and when the window gets the focus again: never
 * on a timer. GNOME, Plasma and Sway say it through the XDG portal, which
 * Tauri listens to; Xfce through the name of the GTK theme (system_theme.rs).
 */
export function followSystemTheme() {
  if (following) return;
  following = true;
  const follow = () => {
    if (get(themeChoice) === "auto") void readSystemTheme();
  };
  // Choosing "Automatic" in Settings asks again too.
  themeChoice.subscribe(follow);
  void getCurrentWindow().onThemeChanged(follow).catch(() => {});
  void listen("desktop-theme-changed", follow).catch(() => {});
  window.addEventListener("focus", follow);
}

/** The button of the sidebar: it chooses the other theme, and the choice stays. */
export function toggleTheme() {
  themeChoice.set(get(theme) === "dark" ? "light" : "dark");
}
