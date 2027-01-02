export type ClientPlatform = 'mac' | 'windows' | 'linux';

export function detectClientPlatform(
  platformHint?: string,
  userAgentHint?: string,
): ClientPlatform {
  const platform =
    platformHint ??
    (typeof navigator !== 'undefined' ? navigator.platform : '');
  const userAgent =
    userAgentHint ??
    (typeof navigator !== 'undefined' ? navigator.userAgent : '');
  const combined = `${platform} ${userAgent}`.toLowerCase();
  if (combined.includes('mac') || combined.includes('darwin')) return 'mac';
  if (combined.includes('win')) return 'windows';
  return 'linux';
}

export function isMacPlatform(
  platformHint?: string,
  userAgentHint?: string,
): boolean {
  return detectClientPlatform(platformHint, userAgentHint) === 'mac';
}

export function revealInFileManagerLabel(
  platform: ClientPlatform = detectClientPlatform(),
): string {
  if (platform === 'mac') return 'Reveal in Finder';
  if (platform === 'windows') return 'Reveal in Explorer';
  return 'Show in File Manager';
}

export function revealWorkspaceLabel(
  platform: ClientPlatform = detectClientPlatform(),
): string {
  if (platform === 'mac') return 'Reveal Workspace in Finder';
  if (platform === 'windows') return 'Reveal Workspace in Explorer';
  return 'Show Workspace in File Manager';
}

export function formatShortcut(
  key: string,
  platform: ClientPlatform = detectClientPlatform(),
): string {
  return platform === 'mac' ? `⌘${key}` : `Ctrl+${key}`;
}
