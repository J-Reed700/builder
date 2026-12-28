// Lightweight, CSP-safe client-side syntax highlighter (pure DOM nodes, zero innerHTML).
import { el } from './dom.js';

const ALIASES = {
  rs: 'rust', rust: 'rust',
  js: 'js', jsx: 'js', mjs: 'js', cjs: 'js', ts: 'js', tsx: 'js', javascript: 'js', typescript: 'js',
  py: 'python', python: 'python',
  go: 'go', golang: 'go',
  sh: 'shell', bash: 'shell', zsh: 'shell', shell: 'shell',
  json: 'json', jsonc: 'json',
  toml: 'toml',
  yaml: 'yaml', yml: 'yaml',
  html: 'html', xml: 'html', svg: 'html',
  css: 'css', scss: 'css',
  sql: 'sql',
};

const EXT_LANG = {
  rs: 'rust', js: 'js', jsx: 'js', mjs: 'js', cjs: 'js', ts: 'js', tsx: 'js',
  py: 'python', go: 'go', sh: 'shell', bash: 'shell', zsh: 'shell',
  json: 'json', toml: 'toml', yaml: 'yaml', yml: 'yaml',
  html: 'html', htm: 'html', xml: 'html', svg: 'html', css: 'css', scss: 'css',
  sql: 'sql', diff: 'diff', patch: 'diff', md: 'markdown',
};

export function langFromPath(path) {
  const ext = String(path || '').split('.').pop().toLowerCase();
  return EXT_LANG[ext] || '';
}

const KEYWORDS = {
  rust: /\b(?:as|async|await|break|const|continue|crate|dyn|else|enum|extern|false|fn|for|if|impl|in|let|loop|match|mod|move|mut|pub|ref|return|self|Self|static|struct|super|trait|true|type|unsafe|use|where|while)\b/,
  js: /\b(?:async|await|break|case|catch|class|const|continue|default|delete|do|else|export|extends|false|finally|for|from|function|if|import|in|instanceof|interface|let|new|null|of|private|public|readonly|return|static|super|switch|this|throw|true|try|type|typeof|undefined|var|void|while|yield)\b/,
  python: /\b(?:and|as|assert|async|await|break|class|continue|def|del|elif|else|except|False|finally|for|from|global|if|import|in|is|lambda|None|nonlocal|not|or|pass|raise|return|True|try|while|with|yield)\b/,
  go: /\b(?:break|case|chan|const|continue|default|defer|else|fallthrough|false|for|func|go|goto|if|import|interface|map|nil|package|range|return|select|struct|switch|true|type|var)\b/,
  shell: /\b(?:case|do|done|elif|else|esac|export|fi|for|function|if|in|local|readonly|return|set|then|unset|until|while)\b/,
  json: /\b(?:true|false|null)\b/,
  toml: /\b(?:true|false)\b/,
  yaml: /\b(?:true|false|null|yes|no)\b/i,
  css: /@[a-z-]+|\b(?:important|inherit|initial|unset|none|auto|flex|grid|block|inline|solid|transparent)\b/,
  sql: /\b(?:SELECT|FROM|WHERE|INSERT|INTO|VALUES|UPDATE|SET|DELETE|CREATE|TABLE|INDEX|DROP|ALTER|JOIN|LEFT|RIGHT|INNER|OUTER|ON|AS|AND|OR|NOT|NULL|IS|IN|ORDER|BY|GROUP|HAVING|LIMIT|OFFSET|DISTINCT|UNION|PRIMARY|KEY|FOREIGN|REFERENCES|DEFAULT|CASE|WHEN|THEN|ELSE|END)\b/i,
};

const GRAMMAR = {
  rust: [
    ['com', /\/\/[^\n]*|\/\*[\s\S]*?\*\//],
    ['str', /"(?:\\.|[^"\\])*"|r#*"[\s\S]*?"#*/],
    ['attr', /#!?\[[^\]]*\]/],
    ['kw', KEYWORDS.rust],
    ['type', /\b[A-Z][A-Za-z0-9_]*\b/],
    ['num', /\b(?:0x[0-9a-fA-F_]+|0b[01_]+|\d[\d_]*(?:\.\d[\d_]*)?)\b/],
  ],
  js: [
    ['com', /\/\/[^\n]*|\/\*[\s\S]*?\*\//],
    ['str', /"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`/],
    ['kw', KEYWORDS.js],
    ['type', /\b[A-Z][A-Za-z0-9_]*\b/],
    ['num', /\b(?:0x[0-9a-fA-F_]+|\d[\d_]*(?:\.\d[\d_]*)?)\b/],
  ],
  python: [
    ['com', /#[^\n]*/],
    ['str', /"""[\s\S]*?"""|'''[\s\S]*?'''|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'/],
    ['attr', /@[A-Za-z_][\w.]*/],
    ['kw', KEYWORDS.python],
    ['type', /\b[A-Z][A-Za-z0-9_]*\b/],
    ['num', /\b(?:0x[0-9a-fA-F_]+|\d[\d_]*(?:\.\d[\d_]*)?)\b/],
  ],
  go: [
    ['com', /\/\/[^\n]*|\/\*[\s\S]*?\*\//],
    ['str', /"(?:\\.|[^"\\])*"|`[^`]*`/],
    ['kw', KEYWORDS.go],
    ['type', /\b(?:string|bool|byte|rune|error|any|u?int(?:8|16|32|64)?|float(?:32|64))\b/],
    ['num', /\b(?:0x[0-9a-fA-F_]+|\d[\d_]*(?:\.\d[\d_]*)?)\b/],
  ],
  shell: [
    ['com', /#[^\n]*/],
    ['str', /"(?:\\.|[^"\\])*"|'[^']*'/],
    ['prop', /\$\{?[\w@*?#!-]+\}?/],
    ['kw', KEYWORDS.shell],
    ['num', /\b\d+\b/],
  ],
  json: [
    ['prop', /"(?:\\.|[^"\\])*"(?=\s*:)/],
    ['str', /"(?:\\.|[^"\\])*"/],
    ['kw', KEYWORDS.json],
    ['num', /-?\b\d+(?:\.\d+)?(?:[eE][+-]?\d+)?\b/],
  ],
  toml: [
    ['com', /#[^\n]*/],
    ['attr', /^\s*\[+[^\]]+\]+/m],
    ['str', /"(?:\\.|[^"\\])*"|'[^']*'/],
    ['prop', /^[\t ]*[A-Za-z0-9_.-]+(?=\s*=)/m],
    ['kw', KEYWORDS.toml],
    ['num', /\b\d+(?:\.\d+)?\b/],
  ],
  yaml: [
    ['com', /#[^\n]*/],
    ['str', /"(?:\\.|[^"\\])*"|'[^']*'/],
    ['prop', /^[\t ]*[A-Za-z0-9_.-]+(?=\s*:)/m],
    ['kw', KEYWORDS.yaml],
    ['num', /\b\d+(?:\.\d+)?\b/],
  ],
  html: [
    ['com', /<!--[\s\S]*?-->/],
    ['str', /"(?:\\.|[^"\\])*"|'[^']*'/],
    ['kw', /<\/?[A-Za-z][\w:-]*/],
    ['prop', /\b[A-Za-z_:][\w:.-]*(?=\s*=)/],
  ],
  css: [
    ['com', /\/\*[\s\S]*?\*\//],
    ['str', /"(?:\\.|[^"\\])*"|'[^']*'/],
    ['attr', /--[A-Za-z0-9_-]+/],
    ['prop', /[a-z-]+(?=\s*:)/],
    ['kw', KEYWORDS.css],
    ['num', /#[0-9a-fA-F]{3,8}\b|\b\d+(?:\.\d+)?(?:px|rem|em|vh|vw|dvh|%|ms|s|deg)?\b/],
  ],
  sql: [
    ['com', /--[^\n]*|\/\*[\s\S]*?\*\//],
    ['str', /'(?:''|[^'])*'/],
    ['kw', KEYWORDS.sql],
    ['num', /\b\d+(?:\.\d+)?\b/],
  ],
};

const CASE_INSENSITIVE = new Set(['sql', 'yaml']);

function compileRules(rules, flags) {
  const combined = new RegExp(rules.map(([, rx]) => `(${rx.source})`).join('|'), flags);
  return { rules, combined };
}

const COMPILED = new Map();
function getGrammar(lang) {
  const canonical = ALIASES[String(lang || '').toLowerCase()];
  if (!canonical) return null;
  if (!COMPILED.has(canonical)) {
    COMPILED.set(canonical, compileRules(GRAMMAR[canonical], CASE_INSENSITIVE.has(canonical) ? 'gmi' : 'gm'));
  }
  return COMPILED.get(canonical);
}

export function highlightCode(code, lang) {
  const fragment = document.createDocumentFragment();
  const grammar = getGrammar(lang);
  if (!grammar) {
    fragment.append(document.createTextNode(code));
    return fragment;
  }
  const { rules, combined } = grammar;
  combined.lastIndex = 0;
  let last = 0, match;
  while ((match = combined.exec(code)) !== null) {
    if (match.index > last) fragment.append(document.createTextNode(code.slice(last, match.index)));
    const group = rules.findIndex((_, idx) => match[idx + 1] !== undefined);
    fragment.append(el('span', `tok-${rules[group][0]}`, match[0]));
    last = combined.lastIndex;
  }
  if (last < code.length) fragment.append(document.createTextNode(code.slice(last)));
  return fragment;
}
