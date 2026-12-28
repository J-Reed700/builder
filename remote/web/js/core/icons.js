// Unified 16px SVG icon primitives built strictly with DOM APIs (zero innerHTML).
const NS = 'http://www.w3.org/2000/svg';

// Every icon is expressed as SVG path `d` commands on a 24x24 stroke grid.
const PATHS = {
  menu: ['M4 7h16', 'M4 12h16', 'M4 17h16'],
  close: ['M6 6l12 12', 'M18 6 6 18'],
  sun: ['M12 8a4 4 0 1 0 0 8 4 4 0 0 0 0-8Z', 'M12 2v2', 'M12 20v2', 'M4.93 4.93l1.41 1.41', 'M17.66 17.66l1.41 1.41', 'M2 12h2', 'M20 12h2', 'M6.34 17.66l-1.41 1.41', 'M19.07 4.93l-1.41 1.41'],
  moon: ['M20.5 14.5A8.5 8.5 0 1 1 9.5 3.5a6.5 6.5 0 0 0 11 11Z'],
  chevronRight: ['M9 6l6 6-6 6'],
  chevronDown: ['M6 9l6 6 6-6'],
  circle: ['M12 5a7 7 0 1 0 0 14 7 7 0 0 0 0-14Z'],
  check: ['M5 13l4 4L19 7'],
  arrowUp: ['M12 19V5', 'M6 11l6-6 6 6'],
  arrowDown: ['M12 5v14', 'M6 13l6 6 6-6'],
  arrowUpRight: ['M7 17 17 7', 'M7 7h10v10'],
  stop: ['M7 7h10v10H7Z'],
  copy: ['M9 9h10v10H9Z', 'M5 15H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v1'],
  rewind: ['M3 12a9 9 0 1 0 3-6.7L3 8', 'M3 3v5h5'],
  sidebar: ['M4 5h16a1 1 0 0 1 1 1v12a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1Z', 'M9 5v14'],
  file: ['M6 3h8l5 5v13H6Z', 'M14 3v5h5'],
  folder: ['M3 6h6l2 2h10v11H3Z'],
  diff: ['M6 7h4', 'M8 5v4', 'M6 17h4', 'M14 6l4 12'],
  activity: ['M3 12h4l3-7 4 14 3-7h4'],
  bot: ['M5 9h14v10H5Z', 'M12 5v4', 'M9 13h.01', 'M15 13h.01'],
  edit: ['M4 20h4l10-10-4-4L4 16v4Z', 'M13 7l4 4'],
  archive: ['M3 5h18v4H3Z', 'M5 9v10h14V9', 'M10 13h4'],
  terminal: ['M4 6l6 6-6 6', 'M12 18h8'],
  paperclip: ['M16 6l-8.5 8.5a3 3 0 0 0 4.24 4.24L19 11.5a4.5 4.5 0 0 0-6.36-6.36L5.5 12.3a6 6 0 0 0 8.49 8.49L20 14.8'],
  sparkles: ['M12 3l2 6 6 2-6 2-2 6-2-6-6-2 6-2 2-6Z'],
  search: ['M10.5 4a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13Z', 'M16 16l4 4'],
  plus: ['M12 5v14', 'M5 12h14'],
};

export function icon(name, extraClass = '') {
  const cls = extraClass ? `icon ${extraClass}` : 'icon';
  const create = document.createElementNS ? tag => document.createElementNS(NS, tag) : tag => document.createElement(tag);
  const svg = create('svg');
  svg.setAttribute('class', cls);
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  for (const d of PATHS[name] || PATHS.circle) {
    const path = create('path');
    path.setAttribute('d', d);
    svg.append(path);
  }
  return svg;
}
