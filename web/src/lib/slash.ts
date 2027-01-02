import type { RemoteCommandSpec } from './types';

export type SlashInput =
  | { kind: 'command'; command: RemoteCommandSpec; args: string }
  /** A lone `/word` that names no command here: a slip, not a message. */
  | { kind: 'unknown'; name: string }
  | { kind: 'message' };

/** What a composer text that starts with `/` means. */
export function parseSlash(
  text: string,
  commands: RemoteCommandSpec[],
): SlashInput {
  const match = text.trim().match(/^(\/[a-z][a-z-]*)(?:\s+([\s\S]*))?$/i);
  if (!match) return { kind: 'message' };
  const name = match[1].toLowerCase();
  const command = commands.find((c) => c.name.toLowerCase() === name);
  if (command) {
    return { kind: 'command', command, args: (match[2] ?? '').trim() };
  }
  return match[2] === undefined
    ? { kind: 'unknown', name }
    : { kind: 'message' };
}

/** Commands that match, those whose name matches before the others. */
export function rankCommands(
  query: string,
  commands: RemoteCommandSpec[],
): RemoteCommandSpec[] {
  const q = query.toLowerCase();
  if (!q) return commands;
  const rank = (c: RemoteCommandSpec): number => {
    const name = c.name.slice(1).toLowerCase();
    if (name === q) return 0;
    if (name.startsWith(q)) return 1;
    if (name.includes(q)) return 2;
    return c.summary.toLowerCase().includes(q) ? 3 : 4;
  };
  return commands
    .map((command) => ({ command, rank: rank(command) }))
    .filter((item) => item.rank < 4)
    .sort((a, b) => a.rank - b.rank)
    .map((item) => item.command);
}
