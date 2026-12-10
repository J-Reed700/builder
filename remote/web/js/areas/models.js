// The model catalog of the chat's profile.
import { api } from '../core/api.js';
import { $, button, card, empty, fmtTokens, guard, tag } from '../core/dom.js';
import { app } from '../core/state.js';

let modelsVersion = 0;
// `choose` sets the chosen model on the chat; the settings dialog, which owns the overrides, passes it.
export async function loadModels(choose) {
  const version = ++modelsVersion;
  const data = await api('models' + (app.selected ? `?session=${encodeURIComponent(app.selected)}` : ''));
  if (version !== modelsVersion) return;
  $('models-meta').textContent = app.selected ? `Profile ${data.profile} · active model ${app.info?.model ?? '…'}` : `Profile ${data.profile} (open a chat to choose its model)`;
  const rows = data.models.map(m => {
    const current = !!app.info && m.id === app.info.model;
    const use = app.selected ? [button(current ? 'Active' : 'Use this model', guard(() => choose(m.id)))] : [];
    if (use[0]) use[0].disabled = current;
    return card(m.id, m.context_window ? [tag(`${fmtTokens(m.context_window)} context`)] : [], use);
  });
  $('models-list').replaceChildren(...(rows.length ? rows : [empty('The profile reports no models.')]));
}

export function resetModels() { modelsVersion++; }
