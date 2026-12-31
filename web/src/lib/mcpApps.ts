import type { McpAppCallResponse } from './types';

export interface McpAppResultMessage {
  type: 'mcp_app_result';
  ok: boolean;
  text: string;
}

/** What an app is told about its tool call once the user answered for it. */
export function approvalResult(
  allow: boolean,
  response: McpAppCallResponse | null,
  failure?: string,
): McpAppResultMessage {
  const type = 'mcp_app_result';
  if (failure) return { type, ok: false, text: failure };
  if (!allow || response?.status === 'denied') {
    return { type, ok: false, text: 'Denied' };
  }
  const result = response?.result;
  return { type, ok: !result?.is_error, text: result?.text || 'Done' };
}
