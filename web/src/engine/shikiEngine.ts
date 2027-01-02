// ============================================================================
// Buildog Studio — Zero-WASM Shiki v4 JS Regex Highlighter with Lazy Grammars
// ============================================================================

import { useEffect, useState } from 'react';
import {
  createCssVariablesTheme,
  createHighlighterCore,
  type HighlighterCore,
  type LanguageRegistration,
} from 'shiki/core';
import { createJavaScriptRegexEngine } from 'shiki/engine/javascript';

export interface HighlightToken {
  content: string;
  color?: string;
  italic?: boolean;
  bold?: boolean;
}

type LangLoader = () => Promise<{ default: LanguageRegistration[] }>;

const LANG_LOADERS: Record<string, LangLoader> = {
  typescript: () => import('shiki/langs/typescript.mjs'),
  tsx: () => import('shiki/langs/tsx.mjs'),
  javascript: () => import('shiki/langs/javascript.mjs'),
  jsx: () => import('shiki/langs/jsx.mjs'),
  rust: () => import('shiki/langs/rust.mjs'),
  python: () => import('shiki/langs/python.mjs'),
  go: () => import('shiki/langs/go.mjs'),
  json: () => import('shiki/langs/json.mjs'),
  toml: () => import('shiki/langs/toml.mjs'),
  yaml: () => import('shiki/langs/yaml.mjs'),
  css: () => import('shiki/langs/css.mjs'),
  html: () => import('shiki/langs/html.mjs'),
  bash: () => import('shiki/langs/bash.mjs'),
  sql: () => import('shiki/langs/sql.mjs'),
  markdown: () => import('shiki/langs/markdown.mjs'),
  java: () => import('shiki/langs/java.mjs'),
};

const LANG_ALIASES: Record<string, string> = {
  ts: 'typescript',
  mts: 'typescript',
  cts: 'typescript',
  tsx: 'tsx',
  js: 'javascript',
  mjs: 'javascript',
  cjs: 'javascript',
  jsx: 'jsx',
  rs: 'rust',
  rust: 'rust',
  py: 'python',
  python: 'python',
  go: 'go',
  golang: 'go',
  json: 'json',
  jsonc: 'json',
  toml: 'toml',
  yml: 'yaml',
  yaml: 'yaml',
  css: 'css',
  scss: 'css',
  html: 'html',
  xml: 'html',
  svg: 'html',
  sh: 'bash',
  shell: 'bash',
  bash: 'bash',
  zsh: 'bash',
  sql: 'sql',
  md: 'markdown',
  markdown: 'markdown',
  java: 'java',
  c: 'c',
  h: 'c',
  cpp: 'cpp',
  cc: 'cpp',
  cxx: 'cpp',
  hpp: 'cpp',
};

export function normalizeLang(raw?: string | null): string | null {
  if (!raw) return null;
  const clean = raw.trim().toLowerCase().replace(/^\./, '');
  if (!clean) return null;
  if (clean in LANG_LOADERS) return clean;
  return LANG_ALIASES[clean] ?? null;
}

export function langFromPath(path?: string | null): string | null {
  if (!path) return null;
  const base = path.split('/').pop() ?? '';
  const dot = base.lastIndexOf('.');
  if (dot <= 0) return null;
  return normalizeLang(base.slice(dot + 1));
}

// Fast zero-latency fallback tokenizer while async Shiki grammar chunk loads
const FALLBACK_RX =
  /(\/\/[^\n]*|#[^\n]*|\/\*[\s\S]*?\*\/|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`|\b(?:async|await|break|case|catch|class|const|continue|default|else|enum|export|extends|false|fn|for|from|function|if|impl|import|in|interface|let|loop|match|mod|mut|new|null|pub|return|self|static|struct|super|switch|this|throw|trait|true|try|type|typeof|undefined|unsafe|use|var|void|where|while|yield|def|elif|except|finally|lambda|pass|raise|with|package|func|defer|go|chan|select)\b|\b\d+(?:\.\d+)?(?:_\d+)*\b|\b[A-Z][A-Za-z0-9_]*\b)/g;

export function fallbackTokenizeLine(line: string): HighlightToken[] {
  if (!line) return [{ content: '' }];
  const tokens: HighlightToken[] = [];
  let last = 0;
  FALLBACK_RX.lastIndex = 0;
  let m = FALLBACK_RX.exec(line);
  while (m !== null) {
    if (m.index > last) {
      tokens.push({ content: line.slice(last, m.index) });
    }
    const val = m[0];
    if (val.startsWith('//') || val.startsWith('#') || val.startsWith('/*')) {
      tokens.push({
        content: val,
        color: 'var(--shiki-token-comment)',
        italic: true,
      });
    } else if (
      val.startsWith('"') ||
      val.startsWith("'") ||
      val.startsWith('`')
    ) {
      tokens.push({ content: val, color: 'var(--shiki-token-string)' });
    } else if (/^\d/.test(val)) {
      tokens.push({ content: val, color: 'var(--shiki-token-constant)' });
    } else if (/^[A-Z]/.test(val)) {
      tokens.push({ content: val, color: 'var(--shiki-token-function)' });
    } else {
      tokens.push({ content: val, color: 'var(--shiki-token-keyword)' });
    }
    last = FALLBACK_RX.lastIndex;
    m = FALLBACK_RX.exec(line);
  }
  if (last < line.length) {
    tokens.push({ content: line.slice(last) });
  }
  return tokens.length > 0 ? tokens : [{ content: line }];
}

const cssVarsTheme = createCssVariablesTheme({
  name: 'studio-vars',
  variablePrefix: '--shiki-',
  variableDefaults: {},
  fontStyle: true,
});

let highlighterPromise: Promise<HighlighterCore> | null = null;
const loadedLangs = new Set<string>();
const pendingLangs = new Map<string, Promise<boolean>>();

// Bounded 256-entry LRU cache keyed by `${lang}\0${code}`
const TOKEN_CACHE_MAX = 256;
const tokenCache = new Map<string, HighlightToken[][]>();

function cacheGet(key: string): HighlightToken[][] | undefined {
  const hit = tokenCache.get(key);
  if (!hit) return undefined;
  tokenCache.delete(key);
  tokenCache.set(key, hit);
  return hit;
}

function cacheSet(key: string, value: HighlightToken[][]): void {
  if (tokenCache.has(key)) tokenCache.delete(key);
  tokenCache.set(key, value);
  if (tokenCache.size > TOKEN_CACHE_MAX) {
    const oldest = tokenCache.keys().next().value;
    if (oldest !== undefined) tokenCache.delete(oldest);
  }
}

async function getHighlighter(): Promise<HighlighterCore> {
  if (!highlighterPromise) {
    highlighterPromise = createHighlighterCore({
      themes: [cssVarsTheme],
      langs: [],
      engine: createJavaScriptRegexEngine({ forgiving: true }),
    });
  }
  return highlighterPromise;
}

async function ensureLang(lang: string): Promise<boolean> {
  if (loadedLangs.has(lang)) return true;
  const loader = LANG_LOADERS[lang];
  if (!loader) return false;
  let pending = pendingLangs.get(lang);
  if (!pending) {
    pending = (async () => {
      try {
        const [hl, mod] = await Promise.all([getHighlighter(), loader()]);
        await hl.loadLanguage(mod.default);
        loadedLangs.add(lang);
        return true;
      } catch {
        return false;
      } finally {
        pendingLangs.delete(lang);
      }
    })();
    pendingLangs.set(lang, pending);
  }
  return pending;
}

export async function highlightCodeAsync(
  code: string,
  rawLang?: string | null,
): Promise<HighlightToken[][] | null> {
  const lang = normalizeLang(rawLang);
  if (!lang || code.length > 180_000) return null;
  const key = `${lang}\0${code}`;
  const cached = cacheGet(key);
  if (cached) return cached;

  const ready = await ensureLang(lang);
  if (!ready) return null;
  try {
    const hl = await getHighlighter();
    const result = hl.codeToTokensBase(code, {
      lang,
      theme: 'studio-vars',
    });
    const lines: HighlightToken[][] = result.map((lineTokens) =>
      lineTokens.length > 0
        ? lineTokens.map((t) => ({
            content: t.content,
            color: t.color,
            italic: Boolean(t.fontStyle && (t.fontStyle & 1)),
            bold: Boolean(t.fontStyle && (t.fontStyle & 2)),
          }))
        : [{ content: '' }],
    );
    cacheSet(key, lines);
    return lines;
  } catch {
    return null;
  }
}

export function getCachedHighlight(
  code: string,
  rawLang?: string | null,
): HighlightToken[][] | null {
  const lang = normalizeLang(rawLang);
  if (!lang) return null;
  return cacheGet(`${lang}\0${code}`) ?? null;
}

/**
 * React hook returning instant syntax tokens (cached Shiki -> fast fallback -> Shiki JS upgrade).
 */
export function useHighlightedLines(
  code: string,
  rawLang?: string | null,
  enabled = true,
): HighlightToken[][] | null {
  const lang = normalizeLang(rawLang);
  const [tokens, setTokens] = useState<HighlightToken[][] | null>(() => {
    if (!enabled || !lang) return null;
    const hit = getCachedHighlight(code, lang);
    if (hit) return hit;
    if (code.length <= 40_000) {
      return code.split('\n').map(fallbackTokenizeLine);
    }
    return null;
  });

  useEffect(() => {
    if (!enabled || !lang) {
      setTokens(null);
      return;
    }
    const hit = getCachedHighlight(code, lang);
    if (hit) {
      setTokens(hit);
      return;
    }
    if (code.length <= 40_000) {
      setTokens(code.split('\n').map(fallbackTokenizeLine));
    }
    let cancelled = false;
    void highlightCodeAsync(code, lang).then((resolved) => {
      if (!cancelled && resolved) {
        setTokens(resolved);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [code, lang, enabled]);

  return tokens;
}
