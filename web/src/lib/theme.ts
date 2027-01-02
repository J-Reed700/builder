import { useCallback, useEffect, useState } from 'react';
import { isDesktopPage, isTauriWindow, pageTheme, startTheme } from './desktop';

export type StudioTheme = 'dark' | 'light';
export type StudioThemePreference = 'system' | 'dark' | 'light';
export type StudioAccent = 'cobalt' | 'amber' | 'cyan' | 'violet';

const THEME_STORAGE_KEY = 'buildog-remote-theme';
const ACCENT_STORAGE_KEY = 'buildog-studio-accent';

function systemTheme(): StudioTheme {
  if (
    typeof window !== 'undefined' &&
    window.matchMedia?.('(prefers-color-scheme: light)').matches
  ) {
    return 'light';
  }
  return 'dark';
}

function detectInitialPreference(): StudioThemePreference {
  try {
    const stored = localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === 'system' || stored === 'light' || stored === 'dark') {
      return stored;
    }
  } catch {
    // Ignore storage access errors
  }
  const attr = document.documentElement.getAttribute('data-theme');
  if (attr === 'light' || attr === 'dark') {
    return attr;
  }
  return 'system';
}

function resolveTheme(pref: StudioThemePreference): StudioTheme {
  return pref === 'system' ? systemTheme() : pref;
}

export function detectInitialAccent(): StudioAccent {
  try {
    const stored = localStorage.getItem(ACCENT_STORAGE_KEY);
    if (
      stored === 'cobalt' ||
      stored === 'amber' ||
      stored === 'cyan' ||
      stored === 'violet'
    ) {
      return stored;
    }
  } catch {
    // Ignore storage access errors
  }
  return 'cobalt';
}

export function applyThemeToDocument(theme: StudioTheme): void {
  document.documentElement.setAttribute('data-theme', theme);
}

export function applyAccentToDocument(accent: StudioAccent): void {
  document.documentElement.setAttribute('data-accent', accent);
}

function runWithViewTransition(
  apply: () => void,
  origin?: { x: number; y: number },
): void {
  const reducedMotion = Boolean(
    window.matchMedia?.('(prefers-reduced-motion: reduce)').matches,
  );
  const doc = document as Document & {
    startViewTransition?: (cb: () => void) => { ready: Promise<void> };
  };
  if (reducedMotion || typeof doc.startViewTransition !== 'function') {
    apply();
    return;
  }
  const x = origin?.x ?? window.innerWidth - 48;
  const y = origin?.y ?? 24;
  const endRadius = Math.hypot(
    Math.max(x, window.innerWidth - x),
    Math.max(y, window.innerHeight - y),
  );
  const transition = doc.startViewTransition(apply);
  void (async () => {
    try {
      await transition.ready;
      document.documentElement.animate?.(
        {
          clipPath: [
            `circle(0px at ${x}px ${y}px)`,
            `circle(${endRadius}px at ${x}px ${y}px)`,
          ],
        },
        {
          duration: 340,
          easing: 'cubic-bezier(0.22, 1, 0.36, 1)',
          pseudoElement: '::view-transition-new(root)',
        },
      );
    } catch {
      // Transition skipped
    }
  })();
}

export function useStudioTheme() {
  const [preference, setPreferenceState] = useState<StudioThemePreference>(() =>
    detectInitialPreference(),
  );
  const [theme, setThemeState] = useState<StudioTheme>(() => {
    const initial = resolveTheme(detectInitialPreference());
    applyThemeToDocument(initial);
    return initial;
  });
  const [accent, setAccentState] = useState<StudioAccent>(() => {
    const initial = detectInitialAccent();
    applyAccentToDocument(initial);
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

  useEffect(() => {
    applyAccentToDocument(accent);
  }, [accent]);

  useEffect(() => {
    if (preference !== 'system' || typeof window.matchMedia !== 'function') {
      return;
    }
    const mq = window.matchMedia('(prefers-color-scheme: light)');
    const onChange = () => {
      const next = mq.matches ? 'light' : 'dark';
      setThemeState(next);
      applyThemeToDocument(next);
    };
    mq.addEventListener?.('change', onChange);
    return () => mq.removeEventListener?.('change', onChange);
  }, [preference]);

  const setThemePreference = useCallback(
    (nextPref: StudioThemePreference, origin?: { x: number; y: number }) => {
      const resolved = resolveTheme(nextPref);
      runWithViewTransition(() => {
        setPreferenceState(nextPref);
        setThemeState(resolved);
        applyThemeToDocument(resolved);
      }, origin);
      try {
        localStorage.setItem(THEME_STORAGE_KEY, nextPref);
      } catch {
        // Ignore storage access errors
      }
      if (isDesktopPage()) {
        void pageTheme(
          resolved === 'light',
          true,
          nextPref === 'system' ? 'system' : undefined,
        ).catch(() => {});
      } else if (isTauriWindow()) {
        void startTheme(
          resolved === 'light',
          true,
          nextPref === 'system' ? 'system' : undefined,
        ).catch(() => {});
      }
    },
    [],
  );

  const setTheme = useCallback(
    (next: StudioTheme, origin?: { x: number; y: number }) => {
      setThemePreference(next, origin);
    },
    [setThemePreference],
  );

  const toggleTheme = useCallback(
    (origin?: { x: number; y: number }) => {
      setTheme(theme === 'dark' ? 'light' : 'dark', origin);
    },
    [theme, setTheme],
  );

  const setAccent = useCallback((next: StudioAccent) => {
    setAccentState(next);
    applyAccentToDocument(next);
    try {
      localStorage.setItem(ACCENT_STORAGE_KEY, next);
    } catch {
      // Ignore storage access errors
    }
  }, []);

  return {
    theme,
    preference,
    accent,
    setTheme,
    setThemePreference,
    toggleTheme,
    setAccent,
  };
}
