// SQLite Journal Time-Travel Scrubber, Token Flamegraph, and Turn Forking.
import { api } from '../core/api.js';
import { $, error, fmtTokens, guard, notice, setText } from '../core/dom.js';
import { app, onSessionOpen } from '../core/state.js';
import { openSession, sessions } from './sessions.js';

let timelineVersion = 0, turns = [], selectedIndex = 0;

function setPct(id, value, total) {
  const node = $(id);
  if (node?.style) node.style.width = `${Math.round((value / Math.max(1, total)) * 100)}%`;
}

function renderTurn(index) {
  if (!turns.length) return;
  selectedIndex = Math.max(0, Math.min(turns.length - 1, index));
  const turn = turns[selectedIndex];
  const tokens = turn.tokens || { system_tools: 0, file_reads: 0, reasoning: 0, output: 0, total: 0 };
  setText($('tt-label'), `Turn ${turn.turn_index} / ${turns.length} · ${turn.label} (${fmtTokens(tokens.total)} tok)`);
  setText($('tt-snapshot'), turn.snapshot_label);
  setPct('fg-sys', tokens.system_tools, tokens.total);
  setPct('fg-read', tokens.file_reads, tokens.total);
  setPct('fg-reason', tokens.reasoning, tokens.total);
  setPct('fg-out', tokens.output, tokens.total);
  for (const article of $('messages').querySelectorAll('article[data-seq]')) {
    const seq = Number(article.dataset.seq);
    article.classList.toggle('tt-future', seq > turn.end_seq);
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
    if (version !== timelineVersion || app.selected !== id) return;
    turns = Array.isArray(data?.turns) ? data.turns : [];
    if (!turns.length) {
      resetTimeline();
      return;
    }
    const slider = $('tt-slider');
    slider.min = '1';
    slider.max = String(turns.length);
    slider.value = String(turns.length);
    $('timeline-panel').hidden = false;
    renderTurn(turns.length - 1);
  } catch {
    if (version === timelineVersion) resetTimeline();
  }
}

export function resetTimeline() {
  timelineVersion++;
  turns = [];
  selectedIndex = 0;
  $('timeline-panel').hidden = true;
  for (const article of $('messages').querySelectorAll('article.tt-future')) {
    article.classList.remove('tt-future');
  }
}

$('tt-slider').oninput = () => {
  if (!turns.length) return;
  const idx = Number($('tt-slider').value) - 1;
  renderTurn(idx);
  const turn = turns[selectedIndex];
  $('messages').querySelector(`article[data-seq="${turn.user_seq}"]`)?.scrollIntoView?.({ behavior: 'smooth', block: 'center' });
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

onSessionOpen(() => loadTimeline());
