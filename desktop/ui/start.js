// The window shown when no project is open.
const { invoke } = window.__TAURI_INTERNALS__;

document.getElementById('open').onclick = () => invoke('start_open', { path: null });

const projects = await invoke('start_projects');
document.getElementById('recent').hidden = !projects.length;
document.getElementById('projects').append(...projects.map(({ name, path }) => {
  const row = document.createElement('li'), button = document.createElement('button');
  const title = document.createElement('strong'), folder = document.createElement('small');
  title.textContent = name;
  folder.textContent = path;
  button.type = 'button';
  button.title = path;
  button.append(title, folder);
  button.onclick = () => invoke('start_open', { path });
  row.append(button);
  return row;
}));
