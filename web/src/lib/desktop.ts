import type {
  DesktopEventDetail,
  HapticKind,
  LauncherProject,
  PageProjectsResponse,
  PageReadyResponse,
  PreviewDetectPortsResponse,
  PreviewViewportPreset,
  PreviewViewportResponse,
} from './types';

interface BuildogDesktopBridge {
  readonly token: string;
  invoke: <T = unknown>(
    command: string,
    args?: Record<string, unknown>,
  ) => Promise<T>;
}

interface TauriInternalsBridge {
  invoke: <T = unknown>(
    command: string,
    args?: Record<string, unknown>,
  ) => Promise<T>;
}

declare global {
  interface Window {
    buildogDesktop?: BuildogDesktopBridge;
    __TAURI_INTERNALS__?: TauriInternalsBridge;
  }
}

function getPageDesktop(): BuildogDesktopBridge | null {
  return window.buildogDesktop ?? null;
}

function getTauriInternals(): TauriInternalsBridge | null {
  return window.__TAURI_INTERNALS__ ?? null;
}

/** True when Mission Control runs inside a Tauri project window (`window.buildogDesktop`). */
export function isDesktopPage(): boolean {
  return getPageDesktop() !== null;
}

/** True when the Launcher runs inside a Tauri window (`window.__TAURI_INTERNALS__` or `buildogDesktop`). */
export function isTauriWindow(): boolean {
  return getPageDesktop() !== null || getTauriInternals() !== null;
}

/** Returns the pre-authenticated local host token injected by Tauri into the project webview. */
export function getDesktopToken(): string | null {
  return getPageDesktop()?.token ?? null;
}

/** Invoke a Tauri command via `buildogDesktop.invoke` or `__TAURI_INTERNALS__.invoke`. */
export async function invokeDesktop<T = unknown>(
  command: string,
  args?: Record<string, unknown>,
): Promise<T> {
  const bridge = getPageDesktop() ?? getTauriInternals();
  if (!bridge) {
    throw new Error(`Desktop bridge unavailable for command "${command}"`);
  }
  try {
    return await bridge.invoke<T>(command, args);
  } catch (reason) {
    throw new Error(reason instanceof Error ? reason.message : String(reason));
  }
}

// ----------------------------------------------------------------------------
// Start Window (Native Project Launcher) Commands
// ----------------------------------------------------------------------------

export async function startProjects(): Promise<LauncherProject[]> {
  return invokeDesktop<LauncherProject[]>('start_projects');
}

export async function startOpen(path: string | null): Promise<void> {
  await invokeDesktop<void>('start_open', { path });
}

export async function startPinProject(
  path: string,
  pinned: boolean,
): Promise<void> {
  await invokeDesktop<void>('start_pin_project', { path, pinned });
}

export async function startRemoveProject(path: string): Promise<void> {
  await invokeDesktop<void>('start_remove_project', { path });
}

export async function startReveal(path: string): Promise<void> {
  await invokeDesktop<void>('start_reveal', { path });
}

export async function startTheme(
  light: boolean,
  remember: boolean,
  preference?: 'system' | 'dark' | 'light',
): Promise<void> {
  if (!isTauriWindow()) return;
  const payload: Record<string, unknown> = { light, remember };
  if (preference) payload.preference = preference;
  await invokeDesktop<void>('start_theme', payload);
}

// ----------------------------------------------------------------------------
// Main Project Window Commands (`page_*`, `update_*`, haptics)
// ----------------------------------------------------------------------------

export async function pageReady(): Promise<PageReadyResponse> {
  return invokeDesktop<PageReadyResponse>('page_ready');
}

export async function pageTheme(
  light: boolean,
  chosen: boolean,
  preference?: 'system' | 'dark' | 'light',
): Promise<void> {
  if (!isDesktopPage()) return;
  const payload: Record<string, unknown> = { light, chosen };
  if (preference) payload.preference = preference;
  await invokeDesktop<void>('page_theme', payload);
}

export async function pageActivity(
  waiting: number,
  finished: boolean,
  extra?: { working?: boolean; progress?: number | null },
): Promise<void> {
  if (!isDesktopPage()) return;
  const payload: Record<string, unknown> = { waiting, finished };
  if (extra?.working !== undefined) payload.working = extra.working;
  if (extra?.progress !== undefined) payload.progress = extra.progress;
  await invokeDesktop<void>('page_activity', payload);
}

export async function pageHaptic(kind: HapticKind): Promise<void> {
  if (!isDesktopPage()) return;
  try {
    await invokeDesktop<void>('page_haptic', { kind });
  } catch {
    // Graceful no-op on hosts without haptic support
  }
}

export async function pageProjects(): Promise<PageProjectsResponse> {
  return invokeDesktop<PageProjectsResponse>('page_projects');
}

export async function pageOpenProject(path: string | null): Promise<void> {
  await invokeDesktop<void>('page_open_project', { path });
}

export async function pageReveal(path: string | null = null): Promise<void> {
  await invokeDesktop<void>('page_reveal', { path });
}

export async function updateInstall(): Promise<void> {
  await invokeDesktop<void>('update_install');
}

export async function updateSkip(version: string): Promise<void> {
  if (!isDesktopPage()) return;
  try {
    await invokeDesktop<void>('update_skip', { version });
  } catch {
    // Graceful no-op if older desktop shell lacks update_skip
  }
}

// ----------------------------------------------------------------------------
// Live Preview Studio 2.0 Commands (`preview_*`)
// ----------------------------------------------------------------------------

export async function previewOpen(address: string): Promise<string> {
  return invokeDesktop<string>('preview_open', { address });
}

export async function previewClose(): Promise<void> {
  await invokeDesktop<void>('preview_close');
}

export async function previewReload(): Promise<void> {
  await invokeDesktop<void>('preview_reload');
}

export async function previewPick(on: boolean): Promise<void> {
  await invokeDesktop<void>('preview_pick', { on });
}

export async function previewSplit(x: number, seq?: number): Promise<void> {
  const payload: Record<string, unknown> =
    seq !== undefined ? { x, seq } : { x };
  await invokeDesktop<void>('preview_split', payload);
}

export async function previewDetectPorts(): Promise<PreviewDetectPortsResponse> {
  if (!isDesktopPage()) return { urls: [] };
  try {
    return await invokeDesktop<PreviewDetectPortsResponse>(
      'preview_detect_ports',
    );
  } catch {
    return { urls: [] };
  }
}

export async function previewNavigate(
  direction: 'back' | 'forward',
): Promise<void> {
  await invokeDesktop<void>('preview_navigate', { direction });
}

export async function previewOpenDevtools(): Promise<void> {
  if (!isDesktopPage()) return;
  try {
    await invokeDesktop<void>('preview_open_devtools');
  } catch {
    // Graceful no-op if desktop shell lacks devtools command
  }
}

export async function previewSetViewport(
  preset: PreviewViewportPreset,
  dims?: { width?: number; height?: number },
): Promise<PreviewViewportResponse | null> {
  if (!isDesktopPage()) return null;
  try {
    return await invokeDesktop<PreviewViewportResponse>(
      'preview_set_viewport',
      { preset, ...dims },
    );
  } catch {
    return null;
  }
}

export async function previewSnapshot(): Promise<string | null> {
  if (!isDesktopPage()) return null;
  try {
    return await invokeDesktop<string>('preview_snapshot');
  } catch {
    return null;
  }
}

// ----------------------------------------------------------------------------
// Native Desktop Event Bus (`CustomEvent('desktop', { detail })`)
// ----------------------------------------------------------------------------

export function subscribeDesktopEvents(
  handler: (detail: DesktopEventDetail) => void,
): () => void {
  const listener = (event: Event) => {
    const custom = event as CustomEvent<DesktopEventDetail>;
    if (custom.detail && typeof custom.detail.type === 'string') {
      handler(custom.detail);
    }
  };
  window.addEventListener('desktop', listener);
  return () => window.removeEventListener('desktop', listener);
}
