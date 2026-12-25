import { useSyncExternalStore } from "react";

// The design system chooses and keeps the theme, as the class `dark` on the root.
const isDark = () => document.documentElement.classList.contains("dark");

function subscribe(changed: () => void) {
  const observer = new MutationObserver(changed);
  observer.observe(document.documentElement, { attributeFilter: ["class"] });
  return () => observer.disconnect();
}

/** Whether the pages are dark now, for what the theme does not color, such as CodeMirror. */
export const useDark = () => useSyncExternalStore(subscribe, isDark);
