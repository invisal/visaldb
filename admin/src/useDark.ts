import { useSyncExternalStore } from "react";

const query = window.matchMedia("(prefers-color-scheme: dark)");

const subscribe = (changed: () => void) => {
  query.addEventListener("change", changed);
  return () => query.removeEventListener("change", changed);
};

/** Whether the system is in dark mode, as `main.tsx` tells Kumo. */
export const useDark = () => useSyncExternalStore(subscribe, () => query.matches);
