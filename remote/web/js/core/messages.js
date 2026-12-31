// Shared transcript message renderer used by both the main conversation and subagent transcripts.
// Supports incremental seq-keyed DOM patching, paired tool call/result execution step cards,
// rich unified diffs for file-editing tools, and per-message hover actions (Copy, Rewind to turn).
import { diffFromToolCall, renderDiff } from './diff.js';
import { copyText, el, fmtBytes } from './dom.js';
import { icon } from './icons.js';
import { describeToolCall, toolVerb } from './inspector.js';
import { prose } from './markdown.js';

const TOOL_DENIED_RX = /^DENIED:/i;
const TOOL_UNCERTAIN_RX = /^(ERROR:\s*Execution uncertain|UNCERTAIN:)/i;
const TOOL_FAIL_RX = /^(DENIED:|NOT RUN:|Error:|Blocked|Failed|CANCELLED:|exit [1-9])/i;
const STEP_LABELS = {
  read_file: 'Read', list_files: 'Listed', search: 'Searched', code_search: 'Searched',
  write_file: 'Wrote', edit_file: 'Edited', multi_edit: 'Edited', apply_patch: 'Patched',
  shell: 'Ran', shell_bg: 'Started', shell_logs: 'Logs', shell_stop: 'Stopped',
  subagent: 'Subagent', read_skill: 'Skill', todo_write: 'Updated steps',
};

function parseArgs(raw) {
  try { return JSON.parse(raw || '{}') || {}; } catch { return {}; }
}

/**
 * Determine the canonical tool outcome (`'ok' | 'denied' | 'failed' | 'uncertain' | null`).
 * Prefers backend-computed `entry.tool_outcome` and falls back to output prefix
 * classification for legacy snapshots (including `DENIED:` so denied calls never
 * render as green checkmarks).
 */
export function classifyToolOutcome(entry) {
  if (!entry) return null;
  if (typeof entry.tool_outcome === 'string' && entry.tool_outcome) {
    return entry.tool_outcome;
  }
  const content = entry.message?.content ?? null;
  if (content === null) return null;
  const trimmed = String(content).trim();
  if (TOOL_DENIED_RX.test(trimmed)) return 'denied';
  if (TOOL_UNCERTAIN_RX.test(trimmed)) return 'uncertain';
  if (TOOL_FAIL_RX.test(trimmed)) return 'failed';
  return 'ok';
}

function fold(key, kind, title, contentNode, extraClass = '', expanded = new Set()) {
  const details = el('details', extraClass ? `${kind} ${extraClass}` : kind);
  details.dataset.key = key;
  details.open = expanded.has(key);
  const summary = el('summary');
  summary.append(icon('chevronRight', 'fold-chevron'), el('span', 'fold-title', title));
  details.append(summary, contentNode);
  return details;
}

function renderStepCard(seq, index, call, pairedResult, expanded, callSummary) {
  const desc = describeToolCall(call);
  const args = parseArgs(call.function.arguments);
  const diffInfo = diffFromToolCall(desc.name, args);
  const resultText = pairedResult?.message?.content ?? null;
  const outcome = classifyToolOutcome(pairedResult);
  const failed = outcome !== null && outcome !== 'ok';
  const key = `${seq}:step:${call.id || index}`;

  const details = el('details', 'tool-step' + (failed ? ' result-err' : ''));
  details.dataset.key = key;
  if (outcome) details.dataset.outcome = outcome;
  details.open = expanded.has(key);

  const summary = el('summary', 'tool-step-summary');
  summary.append(icon('chevronRight', 'fold-chevron'));
  const pill = el('span', 'tool-pill');
  pill.append(toolVerb(desc));
  if (desc.target) pill.append(el('span', 'tool-target', desc.target));
  summary.append(pill);

  const verbWord = STEP_LABELS[desc.name];
  if (callSummary) summary.title = callSummary;
  else if (verbWord && desc.target) summary.title = `${verbWord} ${desc.target}`;

  if (diffInfo && (diffInfo.added || diffInfo.removed)) {
    const stats = el('span', 'diff-stats');
    if (diffInfo.added) stats.append(el('span', 'diff-stat-add', `+${diffInfo.added}`));
    if (diffInfo.removed) stats.append(el('span', 'diff-stat-del', `-${diffInfo.removed}`));
    summary.append(stats);
  }
  const badgeClass = outcome === null ? 'pending' : failed ? 'err' : 'ok';
  const badge = el('span', 'step-status ' + badgeClass);
  badge.append(icon(outcome === null ? 'circle' : failed ? 'close' : 'check'));
  summary.append(badge);

  const body = el('div', 'tool-step-body');
  if (diffInfo) {
    body.append(renderDiff(diffInfo.diff, { path: diffInfo.path }));
  } else if (call.function.arguments && call.function.arguments !== '{}') {
    body.append(el('pre', 'tool-args', `${call.function.name}\n${call.function.arguments}`));
  }
  if (resultText !== null) {
    body.append(el('pre', 'tool-output' + (failed ? ' result-err' : ''), resultText || '(empty output)'));
  }
  details.append(summary, body);
  return details;
}

function buildPairing(entries) {
  const toolByCallId = new Map();
  const callIdsByActive = { true: new Set(), false: new Set() };
  for (const entry of entries) {
    if (entry.message.role === 'assistant' && entry.message.tool_calls?.length) {
      const bucket = callIdsByActive[String(Boolean(entry.active))];
      for (const call of entry.message.tool_calls) if (call.id) bucket.add(call.id);
    }
  }
  const pairedSeqs = new Set();
  for (const entry of entries) {
    const cid = entry.message.role === 'tool' ? entry.message.tool_call_id : null;
    if (cid && callIdsByActive[String(Boolean(entry.active))].has(cid)) {
      toolByCallId.set(`${Boolean(entry.active)}:${cid}`, entry);
      pairedSeqs.add(entry.seq);
    }
  }
  return { toolByCallId, pairedSeqs };
}

function entrySignature(entry, pairedResults, rewindTurns) {
  const m = entry.message;
  return JSON.stringify([
    entry.seq, entry.active, entry.is_from_user ?? null, entry.tool_outcome ?? null,
    entry.call_summaries || null, m.role, m.content ?? '', m.reasoning ?? '',
    m.tool_calls || null, m.images || null, entry.image_markers || null,
    pairedResults.map(r => r ? [r.seq, r.tool_outcome ?? null, r.message.content ?? ''] : null),
    rewindTurns,
  ]);
}

// A note the runtime wrote in the user's role, such as a subagent's report. It belongs
// to the turn it arrives in: prefers backend `entry.is_from_user`, falling back to prefix.
const isNote = entry => {
  const m = entry.message;
  if (m.role !== 'user') return false;
  if (typeof entry.is_from_user === 'boolean') return !entry.is_from_user;
  return Boolean(m.content?.startsWith('[Builder runtime'));
};
/** Whether `entry` starts a turn that has not been taken back. */
export const isActiveTurn = entry => Boolean(entry.active) && entry.message.role === 'user' && !isNote(entry);

function renderArticle(entry, pairedResults, expanded, options, rewindTurns) {
  const m = entry.message, note = isNote(entry);
  const article = el('article', 'message ' + (note ? 'system' : m.role));
  article.dataset.seq = String(entry.seq);
  if (!entry.active) article.setAttribute('aria-disabled', 'true');

  const label = el('div', 'message-label');
  label.append(document.createTextNode((m.role === 'assistant' ? 'BUILDOG' : note ? 'NOTE' : m.role.toUpperCase()) + (entry.active ? '' : ' · REWOUND')));

  if ((m.role === 'assistant' || m.role === 'user') && m.content?.trim() && options.actions !== false) {
    const actions = el('div', 'message-actions');
    const copy = el('button', 'quiet msg-action', 'Copy');
    copy.type = 'button';
    copy.title = 'Copy markdown';
    copy.onclick = () => copyText(m.content, copy, 'Clipboard unavailable. Select the message and copy it manually.');
    actions.append(copy);
    if (m.role === 'user' && entry.active && rewindTurns > 0 && options.onRewind) {
      const rewind = el('button', 'quiet msg-action', 'Rewind here');
      rewind.type = 'button';
      rewind.title = `Rewind ${rewindTurns} ${rewindTurns === 1 ? 'turn' : 'turns'}`;
      rewind.onclick = () => options.onRewind(rewindTurns);
      actions.append(rewind);
    }
    label.append(actions);
  }
  article.append(label);

  if (m.role === 'assistant') {
    if (m.reasoning) {
      const words = m.reasoning.trim().split(/\s+/).filter(Boolean).length;
      const title = words > 0 ? `Thought process · ${words} ${words === 1 ? 'word' : 'words'}` : 'Thought process';
      article.append(fold(`${entry.seq}:thinking`, 'thinking', title, el('pre', '', m.reasoning), '', expanded));
    }
    if (m.content?.trim()) article.append(prose(m.content));
    if (m.tool_calls?.length) {
      const steps = el('div', 'tool-steps');
      m.tool_calls.forEach((call, index) => {
        const callSummary = entry.call_summaries?.[index] || null;
        steps.append(renderStepCard(entry.seq, index, call, pairedResults[index], expanded, callSummary));
      });
      article.append(steps);
    }
  } else if (note) {
    article.append(fold(`${entry.seq}:note`, 'result', 'Background subagent report', el('pre', '', m.content), '', expanded));
  } else if (m.role === 'tool' || m.role === 'system') {
    const content = m.content || '', lineCount = content ? content.split('\n').length : 0;
    const outcome = m.role === 'tool' ? classifyToolOutcome(entry) : null;
    const failed = outcome !== null && outcome !== 'ok';
    const summary = m.role === 'system'
      ? 'Workspace instructions'
      : outcome === 'denied'
        ? 'Tool denied'
        : outcome === 'uncertain'
          ? 'Tool outcome uncertain'
          : failed
            ? 'Tool blocked / error'
            : `Tool result · ${lineCount} ${lineCount === 1 ? 'line' : 'lines'}`;
    article.append(fold(`${entry.seq}:result`, 'result', summary, el('pre', '', content), failed ? 'result-err' : '', expanded));
  } else {
    // Pictures sent with a message show by name, size and dimensions, never as bytes;
    // one whose bytes expired shows the server's marker (the text the model was sent) instead.
    if (m.images?.length) {
      const list = el('ul', 'message-images');
      list.append(...m.images.map((image, at) => el('li', '', entry.image_markers?.[at] ?? `${image.name} · ${fmtBytes(image.bytes)}${image.width && image.height ? ` · ${image.width}×${image.height}` : ''}`)));
      article.append(list);
    }
    if (m.content) article.append(el('pre', '', m.content));
  }
  return article;
}

// Incrementally patch `container` so unchanged articles keep their DOM nodes, preserving
// text selection, horizontal scroll inside code blocks, and open/closed details state.
export function patchMessages(container, entries, options = {}) {
  const { toolByCallId, pairedSeqs } = buildPairing(entries);
  const activeUserSeqs = entries.filter(isActiveTurn).map(e => e.seq);

  const existing = new Map();
  for (const child of Array.from(container.children)) {
    if (child.dataset?.seq) existing.set(child.dataset.seq, child);
  }
  const desired = [];
  for (const entry of entries) {
    if (pairedSeqs.has(entry.seq)) continue;
    const m = entry.message;
    const pairedResults = m.role === 'assistant' && m.tool_calls?.length
      ? m.tool_calls.map(c => (c.id ? toolByCallId.get(`${Boolean(entry.active)}:${c.id}`) || null : null))
      : [];
    const userPos = activeUserSeqs.indexOf(entry.seq);
    const rewindTurns = userPos >= 0 ? activeUserSeqs.length - userPos : 0;
    const key = String(entry.seq);
    const sig = entrySignature(entry, pairedResults, rewindTurns);
    const current = existing.get(key);
    if (current && current.dataset.sig === sig) {
      desired.push(current);
    } else {
      const expanded = new Set(current ? [...current.querySelectorAll('details[open]')].map(n => n.dataset.key) : []);
      const node = renderArticle(entry, pairedResults, expanded, options, rewindTurns);
      node.dataset.sig = sig;
      desired.push(node);
    }
  }

  // Reconcile children in place without wiping unchanged nodes.
  const keep = new Set(desired);
  for (const child of Array.from(container.children)) {
    if (!keep.has(child)) child.remove();
  }
  desired.forEach((node, index) => {
    const at = container.children[index];
    if (at !== node) container.insertBefore(node, at || null);
  });
}
