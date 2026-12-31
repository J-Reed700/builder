// The model catalog of the chat's profile, powering both the composer picker, context meter, and settings dialog.
import { api } from '../core/api.js';
import { $, button, card, el, empty, fmtTokens, guard, notice, tag } from '../core/dom.js';
import { renderInspector } from '../core/inspector.js';
import { app } from '../core/state.js';

let modelsVersion = 0, composerVersion = 0;

function modelsPath() {
  if (app.selected) return `models?session=${encodeURIComponent(app.selected)}`;
  const profile = $('profile').value;
  return profile ? `models?profile=${encodeURIComponent(profile)}` : 'models';
}

function recordContextWindows(models) {
  for (const m of models) {
    if (m.id && m.context_window > 0) app.modelContextWindows.set(m.id, m.context_window);
  }
}

function renderComposerOptions(ids, activeId) {
  const select = $('model'), unique = [];
  for (const id of ids) if (id && !unique.includes(id)) unique.push(id);
  if (activeId && !unique.includes(activeId)) unique.unshift(activeId);
  select.replaceChildren(...unique.map(id => { const o = el('option', '', id); o.value = id; return o; }));
  if (activeId) select.value = activeId;
}

export async function syncComposerModels() {
  const version = ++composerVersion;
  const fallback = app.info?.model || app.newModel || $('profile').selectedOptions?.[0]?.dataset?.model || '';
  try {
    const data = await api(modelsPath());
    if (version !== composerVersion) return;
    recordContextWindows(data.models);
    const ids = data.models.map(m => m.id);
    // A new chat starts on its profile's model, so show that one even when the endpoint does not list it.
    // A profile that names no model runs the one shown, so choose it.
    if (!app.selected && !fallback) app.newModel = ids.find(Boolean) || '';
    const preferred = app.selected ? app.info?.model : fallback;
    renderComposerOptions(ids, preferred || ids[0] || fallback);
    if (app.inspectorOpen) renderInspector();
  } catch {
    if (version !== composerVersion) return;
    renderComposerOptions(fallback ? [fallback] : [], fallback);
  }
}

$('model').onchange = guard(async () => {
  const chosen = $('model').value;
  if (!app.selected) { app.newModel = chosen; return; }
  const result = await api(`sessions/${app.selected}`, { action: 'set_overrides', model: chosen });
  if (result?.id) app.info = result;
  else if (app.info) {
    app.info.model = chosen;
    if (result?.context !== undefined) app.info.context = result.context;
  }
  if (app.inspectorOpen) renderInspector();
  notice(`Model switched to ${chosen}.`);
});

// `choose` sets the chosen model on the chat; the settings dialog, which owns the overrides, passes it.
export async function loadModels(choose) {
  const version = ++modelsVersion;
  const data = await api(modelsPath());
  if (version !== modelsVersion) return;
  recordContextWindows(data.models);
  $('models-meta').textContent = app.selected ? `Profile ${data.profile} · active model ${app.info?.model ?? '…'}` : `Profile ${data.profile} (open a chat to choose its model)`;
  const rows = data.models.map(m => {
    const current = !!app.info && m.id === app.info.model;
    const use = app.selected ? [button(current ? 'Active' : 'Use this model', guard(() => choose(m.id)))] : [];
    if (use[0]) use[0].disabled = current;
    return card(m.id, m.context_window ? [tag(`${fmtTokens(m.context_window)} context`)] : [], use);
  });
  $('models-list').replaceChildren(...(rows.length ? rows : [empty('The profile reports no models.')]));
}

export function resetModels() { modelsVersion++; composerVersion++; app.modelContextWindows.clear(); }
