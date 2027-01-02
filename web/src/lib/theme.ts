import { useCallback, useEffect, useState } from 'react';
import { isDesktopPage, isTauriWindow, pageTheme, startTheme } from './desktop';

export type StudioTheme = 'dark' | 'light';

const THEME_STORAGE_KEY = 'buildog-remote-theme';

function detectInitialTheme(): StudioTheme {
  try {
    const stored = localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === 'light' || stored === 'dark') {
      return stored;
    }
  } catch {
    // Ignore storage access errors
  }
  const attr = document.documentElement.getAttribute('data-theme');
  if (attr === 'light' || attr === 'dark') {
    return attr;
  }
  if (window.matchMedia?.('(prefers-color-scheme: light)').matches) {
    return 'light';
  }
  return 'dark';
}

export function applyThemeToDocument(theme: StudioTheme): void {
  document.documentElement.setAttribute('data-theme', theme);
}

export function useStudioTheme() {
  const [theme, setThemeState] = useState<StudioTheme>(() => {
    const initial = detectInitialTheme();
    applyThemeToDocument(initial);
    return initial;
  });

  useEffect(() => {
    applyThemeToDocument(theme);
    if (isDesktopPage()) {
      void pageTheme(theme === 'light', false).catch(() => {});
    } else if (isTauriWindow()) {
      void startTheme(theme === 'light', false).catch(() => {});
    }
  }, [theme]);

  const setTheme = useCallback((next: StudioTheme) => {
    setThemeState(next);
    applyThemeToDocument(next);
    try {
      localStorage.setItem(THEME_STORAGE_KEY, next);
    } catch {
      // Ignore storage access errors
    }
    if (isDesktopPage()) {
      void pageTheme(next === 'light', true).catch(() => {});
    } else if (isTauriWindow()) {
      void startTheme(next === 'light', true).catch(() => {});
    }
  }, []);

  const toggleTheme = useCallback(() => {
    setTheme(theme === 'dark' ? 'light' : 'dark');
  }, [theme, setTheme]);

  return { theme, setTheme, toggleTheme };
}
