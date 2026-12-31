// What the page knows about the open chat. Every module reads and writes these through the one `app` object, since an imported binding cannot be assigned from another module. State that belongs to one dialog or area lives in that area's module instead.
import { desktop } from './desktop.js';

export const app = {
  token: '', connection: 0, gatewayMode: false,
  selected: null, states: [], subagents: [], subagentApprovals: [], subagentSlots: [], mcpAppApprovals: [], info: null, epoch: 0,
  items: [], nextBefore: null, viewLimited: false, historyKey: '', metaKey: '',
  sessionItems: [], newFolder: '', newModel: '', planMode: false, planFor: '', serverPlanMode: undefined, planDirty: false, attachments: [],
  diffMode: 'split', selectedWorktree: null,
  inspectorOpen: false, inspectorTab: 'activity', sidebarCollapsed: false,
  modelContextWindows: new Map(),
  // The approval the person chose, kept while a chat locked read-only shows its own.
  unlockedApproval: undefined,
  approvalCeiling: undefined,
  readOnlyHost: false,
  approvalTitle: '',
  maxConcurrentRuns: 4,
};

/** Reset all session, host, approval, and view fields cleanly on disconnect. */
export function resetStore() {
  app.selected = null;
  app.states = [];
  app.subagents = [];
  app.subagentApprovals = [];
  app.subagentSlots = [];
  app.mcpAppApprovals = [];
  app.info = null;
  app.items = [];
  app.nextBefore = null;
  app.viewLimited = false;
  app.historyKey = '';
  app.metaKey = '';
  app.sessionItems = [];
  app.newFolder = '';
  app.newModel = '';
  app.planMode = false;
  app.planFor = '';
  app.serverPlanMode = undefined;
  app.planDirty = false;
  app.attachments = [];
  app.diffMode = 'split';
  app.selectedWorktree = null;
  app.inspectorOpen = false;
  app.inspectorTab = 'activity';
  // Keep `sidebarCollapsed`: it is a browser-local localStorage layout preference whose DOM state persists across disconnect.
  app.modelContextWindows.clear();
  app.unlockedApproval = undefined;
  app.approvalCeiling = undefined;
  app.readOnlyHost = false;
  app.approvalTitle = '';
  app.maxConcurrentRuns = 4;
}

const sessionListeners = new Set();
export function onSessionOpen(fn) { sessionListeners.add(fn); }
export function notifySessionOpen(id) { for (const fn of sessionListeners) fn(id); }
export const folderOf = () => app.selected ? app.info?.folder ?? '' : app.newFolder;
export const workspaceQuery = () => folderOf() ? `workspace=${encodeURIComponent(folderOf())}` : '';
export const draftKey = () => app.selected || 'new';
export const state = () => app.states.find(s => s.session === app.selected) || {};
export const active = s => ['running', 'awaiting_approval'].includes(s.phase);
export const busy = () => active(state());
export const compacting = s => (s.compacting || s.operation === 'compact') && ['running', 'maintaining'].includes(s.phase);
export const phaseLabel = phase => ({ idle: 'Ready', running: desktop ? 'Working' : 'Working on your host', awaiting_approval: 'Waiting for approval', maintaining: 'Answer saved · updating memory', complete: 'Answer saved', paused: 'Paused · history saved', failed: 'Stopped · inspect history' })[phase] || 'Ready';
