/**
 * A shortcut as this computer's keyboard shows it: every ⌘ shortcut is also
 * taken with Ctrl, and only Apple keyboards have a ⌘.
 */
export function shortcutLabel(keys: string): string {
  return /Mac|iPhone|iPad/.test(navigator.platform)
    ? keys
    : keys.replaceAll('⌘', 'Ctrl+');
}
