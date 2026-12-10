// The host's HTTP API, the gateway's status route and the remembered token.
import { app } from './state.js';

// A failed request carries the HTTP status and the host's JSON body, so callers
// can act on a structured refusal such as a restore that needs confirmation.
class ApiError extends Error {
  constructor(message, status, body) { super(message); this.status = status; this.body = body; }
}
export async function api(path, body) {
  const version = app.connection;
  const response = await fetch('/api/' + path, {
    method: body ? 'POST' : 'GET',
    headers: { 'X-Builder-Token': app.token, ...(body ? { 'Content-Type': 'application/json' } : {}) },
    body: body ? JSON.stringify(body) : undefined, signal: AbortSignal.timeout(12000), cache: 'no-store',
  });
  const value = await response.json().catch(() => ({ error: `Host returned HTTP ${response.status}` }));
  if (version !== app.connection) throw new Error('Connection changed');
  if (!response.ok) throw new ApiError(value.error || 'Request failed', response.status, value);
  return value;
}
export async function gatewayStatus() {
  const response = await fetch('/api/gateway/status', { method: 'GET', signal: AbortSignal.timeout(12000), cache: 'no-store' });
  const value = await response.json().catch(() => null);
  if (response.status === 404) return null;
  if (!response.ok) { const failure = new Error(value?.error || 'Gateway is unavailable'); failure.gateway = true; throw failure; }
  if (value?.mode !== 'gateway') return null;
  return value;
}
const TOKEN_KEY = 'builder-remote-token';
export function rememberToken(value) { try { if (value) localStorage.setItem(TOKEN_KEY, value); else localStorage.removeItem(TOKEN_KEY); } catch { /* Storage unavailable: the app.token stays in tab memory only. */ } }
export function savedToken() { try { return localStorage.getItem(TOKEN_KEY) || ''; } catch { return ''; } }
