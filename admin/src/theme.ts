import { useSyncExternalStore } from "react";

// The theme that was chosen, kept in the browser. "system" follows the system as it changes.
export type Theme = "system" | "light" | "dark";

const KEY = "visaldb-theme";
const query = window.matchMedia("(prefers-color-scheme: dark)");
const listeners = new Set<() => void>();

function read(): Theme {
  const stored = localStorage.getItem(KEY);
  return stored === "light" || stored === "dark" ? stored : "system";
}

let theme = read();

const isDark = () => theme === "dark" || (theme === "system" && query.matches);

/** Kumo follows data-mode on the root. */
function apply() {
  document.documentElement.dataset.mode = isDark() ? "dark" : "light";
  for (const listener of listeners) {
    listener();
  }
}

/** Called once, before the first render, so that the page does not flash the other theme. */
export function startTheme() {
  apply();
  query.addEventListener("change", apply);
}

export function setTheme(next: Theme) {
  theme = next;
  if (next === "system") {
    localStorage.removeItem(KEY);
  } else {
    localStorage.setItem(KEY, next);
  }
  apply();
}

const subscribe = (changed: () => void) => {
  listeners.add(changed);
  return () => {
    listeners.delete(changed);
  };
};

/** The theme that was chosen. */
export const useTheme = () => useSyncExternalStore(subscribe, () => theme);

/** Whether the pages are dark now, for what Kumo does not color, such as CodeMirror. */
export const useDark = () => useSyncExternalStore(subscribe, isDark);
