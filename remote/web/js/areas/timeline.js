// The turns of the open chat: a slider to look back at one, about how many tokens it took, and a new chat started from it.
import { api } from '../core/api.js';
import { $, error, fmtTokens, guard, notice, setText } from '../core/dom.js';
import { isActiveTurn } from '../core/messages.js';
import { active, app, onSessionOpen, state } from '../core/state.js';
import { openSession, sessions } from './sessions.js';

let timelineVersion = 0, loadedKey = '', turns = [], selectedIndex = 0;

function setPct(id, value, total) {
  $(id).style.width = `${Math.round((value / Math.max(1, total)) * 100)}%`;
}

function renderTurn(index) {
  if (!turns.length) return;
  selectedIndex = Math.max(0, Math.min(turns.length - 1, index));
  const turn = turns[selectedIndex];
  const tokens = turn.tokens || { system_tools: 0, file_reads: 0, reasoning: 0, output: 0, total: 0 };
  setText($('tt-label'), `Turn ${turn.turn_index} / ${turns.length} · ${turn.label} (about ${fmtTokens(tokens.total)} tok)`);
  setText($('tt-snapshot'), turn.snapshot_label);
  setPct('fg-sys', tokens.system_tools, tokens.total);
  setPct('fg-read', tokens.file_reads, tokens.total);
  setPct('fg-reason', tokens.reasoning, tokens.total);
  setPct('fg-out', tokens.output, tokens.total);
  // Nothing comes after the last turn: while it runs, its messages go past the
  // end that was loaded.
  const last = selectedIndex === turns.length - 1;
  for (const article of $('messages').querySelectorAll('article[data-seq]')) {
    article.classList.toggle('tt-future', !last && Number(article.dataset.seq) > turn.end_seq);
  }
}

export async function loadTimeline() {
  if (!app.token || !app.selected) {
    resetTimeline();
    return;
  }
  const version = ++timelineVersion, id = app.selected;
  try {
    const data = await api(`sessions/${encodeURIComponent(id)}/timeline`);
    if (version !== timelineVersion) return;
    // Someone looking at an earlier turn stays on it, since a new chat starts
    // from the turn that is shown.
    const kept = selectedIndex < turns.length - 1 ? turns[selectedIndex].user_seq : null;
    turns = data.turns;
    $('timeline-panel').hidden = !turns.length;
    if (!turns.length) return;
    const found = turns.findIndex(turn => turn.user_seq === kept);
    const index = found < 0 ? turns.length - 1 : found;
    $('tt-slider').max = String(turns.length);
    $('tt-slider').value = String(index + 1);
    renderTurn(index);
  } catch {
    // What is shown stays, and the next change of the chat asks again.
    if (version === timelineVersion) loadedKey = '';
  }
}

/** Follow the chat. The host rereads the whole chat to list its turns, so this
 * asks only when a message was sent or taken back, or a run has ended, and not
 * with every tool call. */
export function refreshTimeline() {
  const asked = app.items.findLast(isActiveTurn)?.seq;
  const key = [app.selected, asked, active(state()) || state().transcript_version].join('|');
  if (key === loadedKey) { renderTurn(selectedIndex); return; }
  loadedKey = key;
  loadTimeline();
}

export function resetTimeline() {
  timelineVersion++;
  loadedKey = '';
  turns = [];
  selectedIndex = 0;
  $('timeline-panel').hidden = true;
  for (const article of $('messages').querySelectorAll('article.tt-future')) {
    article.classList.remove('tt-future');
  }
}

$('tt-slider').oninput = () => {
  if (!turns.length) return;
  renderTurn(Number($('tt-slider').value) - 1);
  $('messages').querySelector(`article[data-seq="${turns[selectedIndex].user_seq}"]`)?.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
};

$('btn-tt-fork').onclick = guard(async () => {
  if (!app.selected || !turns.length) return;
  const turn = turns[selectedIndex];
  $('btn-tt-fork').disabled = true;
  try {
    const forked = await api(`sessions/${encodeURIComponent(app.selected)}/fork`, { up_to_seq: turn.end_seq });
    await sessions();
    await openSession(forked.session_id, forked.title);
    notice(`Forked conversation: ${forked.title}`);
  } catch (e) {
    error(e.message);
  } finally {
    $('btn-tt-fork').disabled = false;
  }
});

onSessionOpen(() => { resetTimeline(); loadTimeline(); });
