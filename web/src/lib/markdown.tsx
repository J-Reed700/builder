// ============================================================================
// Buildog Studio — Block-Memoized Streaming Markdown, Shiki JS & Intra-Line Diffs
// Zero innerHTML / dangerouslySetInnerHTML anywhere.
// ============================================================================

import { memo, type ReactNode } from 'react';
import { CopyButton } from '../components/ui/CopyButton';
import { cn } from '../components/ui/cn';
import {
  computeIntralineDiff,
  myersLineDiff,
  type WordSpan,
} from '../engine/diffEngine';
import {
  langFromPath,
  useHighlightedLines,
  type HighlightToken,
} from '../engine/shikiEngine';

const HUNK_RX = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/;

export type DiffLineKind = 'meta' | 'hunk' | 'add' | 'del' | 'ctx';

export function classifyDiffLines(lines: string[]): DiffLineKind[] {
  let inHunk = false;
  let oldLeft = 0;
  let newLeft = 0;
  return lines.map((line, i) => {
    if (line.startsWith('@@')) {
      const m = line.match(HUNK_RX);
      inHunk = true;
      oldLeft = m ? Number(m[2] ?? 1) : 0;
      newLeft = m ? Number(m[4] ?? 1) : 0;
      return 'hunk';
    }
    const filled = oldLeft <= 0 && newLeft <= 0;
    const nextFile =
      line.startsWith('diff --git ') ||
      (line.startsWith('--- ') &&
        lines[i + 1]?.startsWith('+++ ') &&
        lines[i + 2]?.startsWith('@@'));
    if (inHunk && filled && nextFile) inHunk = false;
    if (!inHunk) {
      if (
        /^(?:diff --git|index |new file|deleted file|old mode|new mode|similarity |rename |copy |--- |\+\+\+ )/.test(
          line,
        )
      ) {
        return 'meta';
      }
      return line.startsWith('+') ? 'add' : line.startsWith('-') ? 'del' : 'ctx';
    }
    if (line.startsWith('+')) {
      newLeft -= 1;
      return 'add';
    }
    if (line.startsWith('-')) {
      oldLeft -= 1;
      return 'del';
    }
    if (!line.startsWith('\\')) {
      oldLeft -= 1;
      newLeft -= 1;
    }
    return 'ctx';
  });
}

export function countDiffStats(diffText: string): {
  added: number;
  removed: number;
} {
  const kinds = classifyDiffLines(String(diffText || '').split('\n'));
  return {
    added: kinds.filter((k) => k === 'add').length,
    removed: kinds.filter((k) => k === 'del').length,
  };
}

export function buildLineDiff(
  path: string,
  oldText: string,
  newText: string,
): string {
  const a = String(oldText ?? '').replace(/\r\n/g, '\n').split('\n');
  const b = String(newText ?? '').replace(/\r\n/g, '\n').split('\n');
  const ops = myersLineDiff(a, b);
  return [
    `--- a/${path}`,
    `+++ b/${path}`,
    `@@ -1,${a.length} +1,${b.length} @@`,
    ...ops.map(([sig, text]) => `${sig}${text}`),
  ].join('\n');
}

export function diffFromToolCall(
  name: string,
  args: Record<string, unknown>,
): { path: string; diff: string; added: number; removed: number } | null {
  const path = String(args.path || args.file_path || '');
  if (name === 'write_file' && typeof args.content === 'string') {
    const lines = args.content
      .replace(/\r\n/g, '\n')
      .replace(/\n$/, '')
      .split('\n');
    const diff = [
      '--- /dev/null',
      `+++ b/${path || 'file'}`,
      `@@ -0,0 +1,${lines.length} @@`,
      ...lines.map((l) => `+${l}`),
    ].join('\n');
    return { path: path || 'file', diff, added: lines.length, removed: 0 };
  }
  if (name === 'edit_file') {
    const oldText =
      args.old ?? args.old_text ?? args.old_string ?? args.search;
    const newText =
      args.new ?? args.new_text ?? args.new_string ?? args.replace;
    if (typeof oldText === 'string' && typeof newText === 'string') {
      const diff = buildLineDiff(path || 'file', oldText, newText);
      return { path: path || 'file', diff, ...countDiffStats(diff) };
    }
  }
  if (name === 'apply_patch') {
    const patch = String(args.patch || args.diff || '');
    if (patch) {
      return { path: path || 'patch', diff: patch, ...countDiffStats(patch) };
    }
  }
  return null;
}

export function describeToolCall(call: {
  function?: { name?: string; arguments?: string };
  name?: string;
  arguments?: unknown;
}): {
  name: string;
  kind: string;
  verb: string;
  target: string;
  args: Record<string, unknown>;
} {
  const name = call.function?.name ?? call.name ?? 'tool';
  let args: Record<string, unknown> = {};
  try {
    if (typeof call.function?.arguments === 'string') {
      args = JSON.parse(call.function.arguments || '{}') || {};
    } else if (call.arguments && typeof call.arguments === 'object') {
      args = call.arguments as Record<string, unknown>;
    }
  } catch {
    args = {};
  }
  const verbMap: Record<string, string> = {
    read_file: 'read',
    list_files: 'list',
    search: 'search',
    code_search: 'code',
    write_file: 'write',
    edit_file: 'edit',
    multi_edit: 'edit',
    apply_patch: 'patch',
    shell: 'shell',
    shell_bg: 'bg',
    shell_logs: 'logs',
    shell_stop: 'stop',
    subagent: 'agent',
    read_skill: 'skill',
    todo_write: 'steps',
  };
  const verb = verbMap[name] || name.replace(/^mcp__/, 'mcp:');
  const kind = /^(write_file|edit_file|multi_edit|apply_patch)$/.test(name)
    ? 'write'
    : /^(shell|shell_bg|shell_stop|mcp__)/.test(name)
      ? 'shell'
      : /^(subagent|read_skill)$/.test(name)
        ? 'agent'
        : 'read';
  const rawTarget =
    args.path ??
    args.key ??
    args.command ??
    args.query ??
    args.pattern ??
    args.description ??
    args.name ??
    args.id ??
    '';
  const lineSuffix = args.start_line
    ? `:${String(args.start_line)}${args.end_line ? `-${String(args.end_line)}` : ''}`
    : '';
  return {
    name,
    kind,
    verb,
    target: `${String(rawTarget)}${lineSuffix}`,
    args,
  };
}

export interface DiffClickPayload {
  path: string;
  line: number;
  side: 'old' | 'new';
  text: string;
}

function renderTokens(tokens: HighlightToken[] | undefined, fallback: string) {
  if (!tokens) return fallback;
  return tokens.map((tok, i) => (
    <span
      key={i}
      style={
        tok.color || tok.italic || tok.bold
          ? {
              color: tok.color,
              fontStyle: tok.italic ? 'italic' : undefined,
              fontWeight: tok.bold ? 600 : undefined,
            }
          : undefined
      }
    >
      {tok.content}
    </span>
  ));
}

function renderWordSpans(spans: WordSpan[], cls: string) {
  return spans.map((sp, i) =>
    sp.changed ? (
      <span key={i} className={cls}>
        {sp.text}
      </span>
    ) : (
      <span key={i}>{sp.text}</span>
    ),
  );
}

export const UnifiedDiffView = memo(function UnifiedDiffView({
  diffText,
  path = 'diff',
  onLineClick,
  activeCommentTarget,
  renderInlineComment,
}: {
  diffText: string;
  path?: string;
  onLineClick?: (payload: DiffClickPayload) => void;
  activeCommentTarget?: DiffClickPayload | null;
  renderInlineComment?: () => ReactNode;
}) {
  const rawLines = String(diffText || '').replace(/\r\n/g, '\n').split('\n');
  if (rawLines.length > 1 && rawLines.at(-1) === '') rawLines.pop();
  const kinds = classifyDiffLines(rawLines);
  const lang = langFromPath(path);

  // Extract clean source lines for batch Shiki highlighting
  const cleanLines = rawLines.map((line, i) => {
    const k = kinds[i];
    return k === 'add' || k === 'del' || line.startsWith(' ')
      ? line.slice(1)
      : line;
  });
  const highlighted = useHighlightedLines(
    cleanLines.join('\n'),
    lang,
    Boolean(lang && rawLines.length <= 800),
  );

  // Pre-compute intra-line word diffs for 1-to-1 del/add pairs
  const intraMap = new Map<number, { spans: WordSpan[]; cls: string }>();
  for (let i = 0; i < rawLines.length - 1; i += 1) {
    if (kinds[i] === 'del' && kinds[i + 1] === 'add') {
      const { oldSpans, newSpans } = computeIntralineDiff(
        cleanLines[i],
        cleanLines[i + 1],
      );
      intraMap.set(i, { spans: oldSpans, cls: 'diff-word-del' });
      intraMap.set(i + 1, { spans: newSpans, cls: 'diff-word-add' });
      i += 1;
    }
  }

  let oldNum = 1;
  let newNum = 1;

  return (
    <div className="diff-view overflow-x-auto bg-code-bg font-mono text-[11.5px]">
      <div className="diff-lines">
        {rawLines.map((line, i) => {
          const k = kinds[i];
          if (k === 'meta') return null;
          if (k === 'hunk') {
            const m = line.match(HUNK_RX);
            if (m) {
              oldNum = Number(m[1]);
              newNum = Number(m[3]);
            }
            return (
              <div
                key={i}
                className="diff-line diff-hunk flex items-center justify-between gap-2 bg-accent-soft/35 px-2 py-0.5 text-accent"
              >
                <div className="flex min-w-0 items-center">
                  <span className="w-8 shrink-0 pr-2 text-right text-[10px] opacity-60 select-none">
                    ···
                  </span>
                  <span className="w-8 shrink-0 pr-2 text-right text-[10px] opacity-60 select-none">
                    ···
                  </span>
                  <span className="whitespace-pre">{line}</span>
                </div>
              </div>
            );
          }

          const isAdd = k === 'add';
          const isDel = k === 'del';
          const oNum = isAdd ? null : oldNum++;
          const nNum = isDel ? null : newNum++;
          const lineNum = nNum ?? oNum ?? 1;
          const side: 'old' | 'new' = isDel ? 'old' : 'new';
          const cleanCode = cleanLines[i];
          const intra = intraMap.get(i);
          const showComment = Boolean(
            renderInlineComment &&
              activeCommentTarget &&
              activeCommentTarget.path === path &&
              activeCommentTarget.line === lineNum &&
              activeCommentTarget.side === side,
          );

          return (
            <div key={i}>
              <div
                onClick={
                  onLineClick
                    ? () =>
                        onLineClick({
                          path,
                          line: lineNum,
                          side,
                          text: cleanCode,
                        })
                    : undefined
                }
                className={cn(
                  'diff-line group flex items-stretch px-2 py-0.5 leading-relaxed',
                  onLineClick && 'cursor-pointer hover:brightness-110',
                  isAdd && 'diff-add bg-green-soft/65 text-ink',
                  isDel && 'diff-del bg-rose-soft/65 text-ink-soft',
                  !isAdd && !isDel && 'diff-ctx text-muted',
                )}
              >
                <span className="w-8 shrink-0 pr-2 text-right text-[10px] text-faint tabular-nums select-none">
                  {oNum ?? ''}
                </span>
                <span className="w-8 shrink-0 pr-2 text-right text-[10px] text-faint tabular-nums select-none">
                  {nNum ?? ''}
                </span>
                <span className="w-4 shrink-0 text-faint select-none">
                  {isAdd ? '+' : isDel ? '-' : ' '}
                </span>
                <span className="whitespace-pre">
                  {intra
                    ? renderWordSpans(intra.spans, intra.cls)
                    : renderTokens(highlighted?.[i], cleanCode)}
                </span>
              </div>
              {showComment && renderInlineComment?.()}
            </div>
          );
        })}
      </div>
    </div>
  );
});

interface SplitCellModel {
  kind: 'add' | 'del' | 'ctx';
  num: number;
  newNum?: number;
  sign: string;
  text: string;
  srcIdx: number;
}

export const SplitDiffView = memo(function SplitDiffView({
  diffText,
  path = 'diff',
  onLineClick,
  activeCommentTarget,
  renderInlineComment,
}: {
  diffText: string;
  path?: string;
  onLineClick?: (payload: DiffClickPayload) => void;
  activeCommentTarget?: DiffClickPayload | null;
  renderInlineComment?: () => ReactNode;
}) {
  const rawLines = String(diffText || '').replace(/\r\n/g, '\n').split('\n');
  if (rawLines.length > 1 && rawLines.at(-1) === '') rawLines.pop();
  const kinds = classifyDiffLines(rawLines);
  const lang = langFromPath(path);

  const cleanLines = rawLines.map((line, i) => {
    const k = kinds[i];
    return k === 'add' || k === 'del' || line.startsWith(' ')
      ? line.slice(1)
      : line;
  });
  const highlighted = useHighlightedLines(
    cleanLines.join('\n'),
    lang,
    Boolean(lang && rawLines.length <= 800),
  );

  type RowItem =
    | { type: 'hunk'; text: string }
    | {
        type: 'pair';
        left: SplitCellModel | null;
        right: SplitCellModel | null;
        oldSpans?: WordSpan[];
        newSpans?: WordSpan[];
      };

  const rows: RowItem[] = [];
  let oldNum = 1;
  let newNum = 1;
  let dels: SplitCellModel[] = [];
  let adds: SplitCellModel[] = [];

  const flush = () => {
    const count = Math.max(dels.length, adds.length);
    for (let k = 0; k < count; k += 1) {
      const left = dels[k] ?? null;
      const right = adds[k] ?? null;
      const intra =
        left && right ? computeIntralineDiff(left.text, right.text) : null;
      rows.push({
        type: 'pair',
        left,
        right,
        oldSpans: intra?.oldSpans,
        newSpans: intra?.newSpans,
      });
    }
    dels = [];
    adds = [];
  };

  for (let i = 0; i < rawLines.length; i += 1) {
    const line = rawLines[i];
    const kind = kinds[i];
    if (kind === 'meta') continue;
    if (kind === 'hunk') {
      flush();
      const m = line.match(HUNK_RX);
      if (m) {
        oldNum = Number(m[1]);
        newNum = Number(m[3]);
      }
      rows.push({ type: 'hunk', text: line });
      continue;
    }
    if (kind === 'del') {
      dels.push({
        kind: 'del',
        num: oldNum++,
        sign: '-',
        text: cleanLines[i],
        srcIdx: i,
      });
      continue;
    }
    if (kind === 'add') {
      adds.push({
        kind: 'add',
        num: newNum++,
        sign: '+',
        text: cleanLines[i],
        srcIdx: i,
      });
      continue;
    }
    flush();
    const o = oldNum++;
    const n = newNum++;
    rows.push({
      type: 'pair',
      left: {
        kind: 'ctx',
        num: o,
        newNum: n,
        sign: ' ',
        text: cleanLines[i],
        srcIdx: i,
      },
      right: {
        kind: 'ctx',
        num: n,
        sign: ' ',
        text: cleanLines[i],
        srcIdx: i,
      },
    });
  }
  flush();

  const renderCell = (
    cell: SplitCellModel | null,
    sideColumn: 'left' | 'right',
    wordSpans?: WordSpan[],
  ) => {
    if (!cell) {
      return (
        <div className="diff-split-cell diff-empty flex w-1/2 bg-bg-subtle/20 px-1.5 py-0.5" />
      );
    }
    const line = cell.newNum ?? cell.num;
    const side: 'old' | 'new' = cell.kind === 'del' ? 'old' : 'new';
    const kindClass =
      cell.kind === 'add'
        ? 'diff-add bg-green-soft/65 text-ink'
        : cell.kind === 'del'
          ? 'diff-del bg-rose-soft/65 text-ink-soft'
          : sideColumn === 'left'
            ? 'diff-ctx diff-ctx-left text-muted'
            : 'diff-ctx text-muted';

    return (
      <button
        type="button"
        data-line={`L${line}`}
        data-side={side}
        onClick={
          onLineClick
            ? () => onLineClick({ path, line, side, text: cell.text })
            : undefined
        }
        className={cn(
          'diff-split-cell flex w-1/2 min-w-0 items-stretch px-1.5 py-0.5 text-left font-mono text-[11px]',
          kindClass,
          onLineClick && 'clickable cursor-pointer hover:brightness-110',
        )}
      >
        <span className="diff-split-num w-7 shrink-0 pr-1.5 text-right text-[10px] text-faint tabular-nums select-none">
          {cell.num}
        </span>
        <span className="diff-split-sign w-3.5 shrink-0 text-faint select-none">
          {cell.sign}
        </span>
        <span className="diff-split-code whitespace-pre">
          {wordSpans
            ? renderWordSpans(
                wordSpans,
                cell.kind === 'del' ? 'diff-word-del' : 'diff-word-add',
              )
            : renderTokens(highlighted?.[cell.srcIdx], cell.text)}
        </span>
      </button>
    );
  };

  return (
    <div className="diff-split-container">
      <div className="diff-view overflow-x-auto bg-code-bg font-mono text-[11px]">
        <div className="diff-split min-w-[38rem]">
          {rows.map((row, idx) => {
            if (row.type === 'hunk') {
              return (
                <div
                  key={idx}
                  className="diff-split-hunk bg-accent-soft/35 px-2.5 py-0.5 text-accent"
                >
                  {row.text}
                </div>
              );
            }

            const matchesLeft = Boolean(
              activeCommentTarget &&
                activeCommentTarget.path === path &&
                row.left &&
                activeCommentTarget.side ===
                  (row.left.kind === 'del' ? 'old' : 'new') &&
                activeCommentTarget.line === (row.left.newNum ?? row.left.num),
            );
            const matchesRight = Boolean(
              activeCommentTarget &&
                activeCommentTarget.path === path &&
                row.right &&
                activeCommentTarget.side ===
                  (row.right.kind === 'del' ? 'old' : 'new') &&
                activeCommentTarget.line ===
                  (row.right.newNum ?? row.right.num),
            );

            return (
              <div key={idx}>
                <div className="diff-split-row flex divide-x divide-line/60">
                  {renderCell(row.left, 'left', row.oldSpans)}
                  {renderCell(row.right, 'right', row.newSpans)}
                </div>
                {renderInlineComment && (matchesLeft || matchesRight) && (
                  <div>{renderInlineComment()}</div>
                )}
              </div>
            );
          })}
        </div>
      </div>
    </div>
  );
});

// ----------------------------------------------------------------------------
// Pure-React Block-Memoized Streaming Markdown (GFM Tables, Tasks, Quotes, Shiki)
// Zero innerHTML anywhere.
// ----------------------------------------------------------------------------

function renderSafeLink(text: string, href: string, key: number): ReactNode {
  let parsed: URL | null = null;
  try {
    parsed = new URL(href);
  } catch {
    parsed = null;
  }
  const named = text.trim().match(/^(?:https?:\/\/)?([^\s/:?#]+\.[^\s/:?#]+)/i);
  const unsafe =
    !parsed ||
    !/^https?:$/.test(parsed.protocol) ||
    Boolean(parsed.username) ||
    Boolean(parsed.password);

  if (unsafe || (named && named[1].toLowerCase() !== parsed!.hostname)) {
    return (
      <span key={key}>
        {`${text} (${unsafe ? 'link removed: ' : 'not linked, it points to '}${href})`}
      </span>
    );
  }
  return (
    <span key={key}>
      <a
        href={parsed!.href}
        target="_blank"
        rel="noopener noreferrer"
        className="text-accent underline decoration-accent/45 underline-offset-2 hover:decoration-accent"
      >
        {text}
      </a>
      {!named && (
        <span className="link-host text-xs text-faint">{` (${parsed!.host})`}</span>
      )}
    </span>
  );
}

export function renderInlineMarkdown(text: string): ReactNode[] {
  const pattern =
    /(`[^`\n]+`|\*\*[^*\n]+\*\*|~~[^~\n]+~~|\*[^*\n]+\*|\[[^\]\n]+\]\((https?:\/\/[^\s)]+)\))/g;
  const out: ReactNode[] = [];
  let last = 0;
  let key = 0;
  let match = pattern.exec(text);

  while (match !== null) {
    if (match.index > last) {
      out.push(text.slice(last, match.index));
    }
    const piece = match[0];
    key += 1;
    if (piece.startsWith('`')) {
      out.push(
        <code
          key={key}
          className="rounded-md border border-line bg-raised/85 px-1.5 py-0.5 font-mono text-[12px] text-ink"
        >
          {piece.slice(1, -1)}
        </code>,
      );
    } else if (piece.startsWith('**')) {
      out.push(
        <strong key={key} className="font-semibold text-ink">
          {renderInlineMarkdown(piece.slice(2, -2))}
        </strong>,
      );
    } else if (piece.startsWith('~~')) {
      out.push(
        <del key={key} className="text-muted">
          {renderInlineMarkdown(piece.slice(2, -2))}
        </del>,
      );
    } else if (piece.startsWith('*')) {
      out.push(<em key={key}>{renderInlineMarkdown(piece.slice(1, -1))}</em>);
    } else {
      const label = piece.slice(1, piece.indexOf(']('));
      out.push(renderSafeLink(label, match[2], key));
    }
    last = pattern.lastIndex;
    match = pattern.exec(text);
  }
  if (last < text.length) {
    out.push(text.slice(last));
  }
  return out;
}

const ShikiCodeBlock = memo(function ShikiCodeBlock({
  lang,
  code,
}: {
  lang: string;
  code: string;
}) {
  const highlighted = useHighlightedLines(code, lang, Boolean(lang));
  const rawLines = code.split('\n');

  return (
    <div className="code-block overflow-hidden rounded-xl border border-line bg-code-bg shadow-studio-sm">
      <div className="code-heading flex items-center justify-between border-b border-line bg-bg-subtle/80 px-3 py-1.5 text-[11px] text-muted">
        <span className="code-lang font-mono text-[11px] font-medium">
          {lang || 'code'}
        </span>
        <CopyButton text={code} />
      </div>
      {/^(diff|patch)$/i.test(lang) ? (
        <UnifiedDiffView diffText={code} />
      ) : (
        <pre className="m-0 overflow-x-auto p-3 font-mono text-[12px] leading-relaxed text-ink">
          {highlighted
            ? highlighted.map((tokens, i) => (
                <span key={i}>
                  {renderTokens(tokens, rawLines[i] ?? '')}
                  {i < highlighted.length - 1 ? '\n' : ''}
                </span>
              ))
            : code}
        </pre>
      )}
    </div>
  );
});

function parseTableRow(line: string): string[] {
  return line
    .trim()
    .replace(/^\|/, '')
    .replace(/\|$/, '')
    .split('|')
    .map((cell) => cell.trim());
}

const TABLE_SEP_RX = /^\s*\|?(?:\s*:?-+:?\s*\|)+\s*:?-+:?\s*\|?\s*$/;

const MarkdownSegment = memo(function MarkdownSegment({
  part,
}: {
  part: string;
}) {
  if (part.startsWith('```')) {
    const firstNl = part.indexOf('\n');
    const lang = part.slice(3, firstNl).trim();
    const code = part.slice(firstNl + 1).replace(/\n```\s*$/, '');
    return <ShikiCodeBlock lang={lang} code={code} />;
  }

  const lines = part.split('\n');
  const blocks: ReactNode[] = [];
  let i = 0;
  let para: string[] = [];

  const flushPara = () => {
    const joined = para.join('\n').trim();
    para = [];
    if (joined) {
      blocks.push(
        <p key={`p-${blocks.length}`} className="m-0 whitespace-pre-wrap">
          {renderInlineMarkdown(joined)}
        </p>,
      );
    }
  };

  while (i < lines.length) {
    const line = lines[i];

    // GFM Pipe Table
    if (
      line.includes('|') &&
      i + 1 < lines.length &&
      TABLE_SEP_RX.test(lines[i + 1])
    ) {
      flushPara();
      const headers = parseTableRow(line);
      i += 2;
      const bodyRows: string[][] = [];
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
        bodyRows.push(parseTableRow(lines[i]));
        i += 1;
      }
      blocks.push(
        <div
          key={`tbl-${i}`}
          className="overflow-x-auto rounded-xl border border-line bg-bg-subtle/40"
        >
          <table className="w-full border-collapse text-left text-xs">
            <thead className="border-b border-line bg-bg-subtle/80 text-[11px] font-semibold text-muted">
              <tr>
                {headers.map((h, hi) => (
                  <th key={hi} className="px-3 py-2">
                    {renderInlineMarkdown(h)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-line/70">
              {bodyRows.map((row, ri) => (
                <tr key={ri} className="hover:bg-hover/40">
                  {row.map((cell, ci) => (
                    <td key={ci} className="px-3 py-1.5 text-ink-soft">
                      {renderInlineMarkdown(cell)}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>,
      );
      continue;
    }

    // Blockquote
    if (/^\s*>\s?/.test(line)) {
      flushPara();
      const quoteLines: string[] = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) {
        quoteLines.push(lines[i].replace(/^\s*>\s?/, ''));
        i += 1;
      }
      blocks.push(
        <blockquote
          key={`bq-${i}`}
          className="m-0 border-l-2 border-accent/60 bg-bg-subtle/40 py-1.5 pr-3 pl-3.5 text-ink-soft"
        >
          {renderInlineMarkdown(quoteLines.join('\n'))}
        </blockquote>,
      );
      continue;
    }

    const heading = line.match(/^(#{1,4})\s+(.+)$/);
    if (heading) {
      flushPara();
      const level = heading[1].length;
      const inner = renderInlineMarkdown(heading[2].trim());
      blocks.push(
        level === 1 ? (
          <h1
            key={`h-${i}`}
            className="m-0 mt-1 text-base font-semibold tracking-[-0.015em] text-ink"
          >
            {inner}
          </h1>
        ) : level === 2 ? (
          <h2
            key={`h-${i}`}
            className="m-0 mt-1 text-[15px] font-semibold tracking-[-0.01em] text-ink"
          >
            {inner}
          </h2>
        ) : (
          <h3 key={`h-${i}`} className="m-0 text-sm font-semibold text-ink">
            {inner}
          </h3>
        ),
      );
      i += 1;
      continue;
    }

    if (/^\s*(?:---|\*\*\*|___)\s*$/.test(line)) {
      flushPara();
      blocks.push(<hr key={`hr-${i}`} className="my-1.5 border-line" />);
      i += 1;
      continue;
    }

    const ordered = /^\s*\d+\.\s+/.test(line);
    if (ordered || /^\s*[-*]\s+/.test(line)) {
      flushPara();
      const itemRx = ordered ? /^\s*\d+\.\s+(.+)$/ : /^\s*[-*]\s+(.+)$/;
      const items: ReactNode[] = [];
      while (i < lines.length && itemRx.test(lines[i])) {
        const m = lines[i].match(itemRx);
        const body = m ? m[1] : lines[i];
        const task = !ordered ? body.match(/^\[( |x|X)\]\s+(.*)$/) : null;
        if (task) {
          const done = task[1].toLowerCase() === 'x';
          items.push(
            <li key={i} className="flex list-none items-start gap-2 -ml-4">
              <span
                aria-hidden="true"
                className={cn(
                  'mt-1 inline-flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded border text-[9px]',
                  done
                    ? 'border-green bg-green-soft text-green'
                    : 'border-line-strong bg-raised',
                )}
              >
                {done ? '✓' : ''}
              </span>
              <span className={cn(done && 'text-muted line-through')}>
                {renderInlineMarkdown(task[2])}
              </span>
            </li>,
          );
        } else {
          items.push(<li key={i}>{renderInlineMarkdown(body)}</li>);
        }
        i += 1;
      }
      blocks.push(
        ordered ? (
          <ol key={`ol-${i}`} className="m-0 list-decimal space-y-1 pl-5">
            {items}
          </ol>
        ) : (
          <ul key={`ul-${i}`} className="m-0 list-disc space-y-1 pl-5">
            {items}
          </ul>
        ),
      );
      continue;
    }

    if (!line.trim()) flushPara();
    else para.push(line);
    i += 1;
  }
  flushPara();

  return <div className="flex flex-col gap-2">{blocks}</div>;
});

function closeOpenFence(content: string): string {
  const normalized = content.replace(/\r\n/g, '\n');
  const fences = normalized.match(/^```/gm);
  return fences && fences.length % 2 === 1 ? `${normalized}\n\`\`\`` : normalized;
}

export const MarkdownProse = memo(function MarkdownProse({
  content,
}: {
  content: string;
}) {
  const normalized = closeOpenFence(content || '');
  const segments = normalized.split(/(^```[^\n]*\n[\s\S]*?^```\s*$)/gm);

  return (
    <div className="prose editorial-prose flex flex-col gap-2.5 text-[13.5px] leading-[1.6] break-words [overflow-wrap:anywhere]">
      {segments.map((part, segIdx) =>
        part ? <MarkdownSegment key={segIdx} part={part} /> : null,
      )}
    </div>
  );
});
