import { useCallback, useEffect, useState } from "react";

import { Icon } from "./Icon.tsx";

type Theme = "light" | "dark";

/** Shared with the script in index.html that sets the theme before the first paint. */
const STORAGE_KEY = "agent-traces.theme";

function chosenTheme(): Theme | undefined {
  try {
    const value = localStorage.getItem(STORAGE_KEY);
    return value === "light" || value === "dark" ? value : undefined;
  } catch {
    return undefined;
  }
}

function systemTheme(): Theme {
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light";
}

/** The theme on the root element: the person's choice once they make one, and the OS preference until then. */
function useTheme(): [Theme, (theme: Theme) => void] {
  const [theme, setTheme] = useState<Theme>(() => chosenTheme() ?? systemTheme());

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
  }, [theme]);

  useEffect(() => {
    const query = window.matchMedia("(prefers-color-scheme: dark)");
    const followSystem = () => {
      if (!chosenTheme()) setTheme(systemTheme());
    };
    query.addEventListener("change", followSystem);
    return () => query.removeEventListener("change", followSystem);
  }, []);

  const choose = useCallback((next: Theme) => {
    try {
      localStorage.setItem(STORAGE_KEY, next);
    } catch {
      // Without storage the choice lasts until the page reloads.
    }
    setTheme(next);
  }, []);

  return [theme, choose];
}

/** The design system's ThemeSwitch: two explicit choices, Dark and Light. */
export function ThemeSwitch() {
  const [theme, choose] = useTheme();
  return (
    <div className="sp-theme-switch" role="group" aria-label="Theme">
      <button type="button" aria-pressed={theme === "dark"} aria-label="Dark" onClick={() => choose("dark")}>
        <Icon name="bedtime" className="at-theme-icon" />
      </button>
      <button type="button" aria-pressed={theme === "light"} aria-label="Light" onClick={() => choose("light")}>
        <Icon name="wb_sunny" className="at-theme-icon" />
      </button>
    </div>
  );
}
