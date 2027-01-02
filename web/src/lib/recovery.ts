// ============================================================================
// Buildog Studio — Run Phase Semantics, Attached Context & Uncertain POST Safety
// ============================================================================

import type { PickedElement, RunPhase, RunSnapshot } from './types';

export interface DiffCommentAttachment {
  id: string;
  path: string;
  line: number;
  removed?: boolean;
  text: string;
  worktree?: string | null;
  comment: string;
}

export interface ElementCommentAttachment {
  id: string;
  url: string;
  element: PickedElement;
}

export type ComposerCommentItem =
  | DiffCommentAttachment
  | ElementCommentAttachment;

export function isElementAttachment(
  item: ComposerCommentItem,
): item is ElementCommentAttachment {
  return 'element' in item;
}

export function formatDiffCommentLine(item: DiffCommentAttachment): string {
  const quoted = item.removed
    ? ` (removed line, was \`${item.text.trim().slice(0, 200)}\`)`
    : '';
  const place = item.worktree
    ? ` in the worktree of subagent "${item.worktree}"`
    : '';
  return `${item.path}:${item.line}${quoted}${place}: ${item.comment}`;
}

export function formatPickedElementLine(item: ElementCommentAttachment): string {
  const { tag = '<div>', text, component, source, selector, size } = item.element;
  const facts = [
    text && `text "${text}"`,
    component && `component ${component}`,
    source && `written in ${source}`,
    `selector \`${selector}\``,
    size && `${size} px`,
    `on ${item.url}`,
  ];
  return `\`${tag}\`: ${facts.filter(Boolean).join(', ')}`;
}

export function formatPickedElementChipLabel(
  item: ElementCommentAttachment,
): string {
  const tagShort = (item.element.tag || '<div>').replace(/[\s>].*/s, '>');
  return [
    item.element.component || tagShort,
    item.element.text && `“${item.element.text}”`,
  ]
    .filter(Boolean)
    .join(' ');
}

export function formatAttachedCommentsBlock(
  items: ComposerCommentItem[],
): string {
  const elements = items.filter(isElementAttachment);
  const comments = items.filter(
    (item): item is DiffCommentAttachment => !isElementAttachment(item),
  );
  const blocks: string[] = [];
  if (comments.length > 0) {
    blocks.push(
      `Inline diff review comments:\n${comments
        .map((c) => `- ${formatDiffCommentLine(c)}`)
        .join('\n')}`,
    );
  }
  if (elements.length > 0) {
    blocks.push(
      `Elements picked in the preview of the running app:\n${elements
        .map((e) => `- ${formatPickedElementLine(e)}`)
        .join('\n')}`,
    );
  }
  return blocks.join('\n\n');
}

export function isRunActive(snapshot?: Partial<RunSnapshot> | null): boolean {
  return (
    snapshot?.phase === 'running' || snapshot?.phase === 'awaiting_approval'
  );
}

export function isRunCompacting(
  snapshot?: Partial<RunSnapshot> | null,
): boolean {
  if (!snapshot) return false;
  return (
    Boolean(snapshot.compacting || snapshot.operation === 'compact') &&
    (snapshot.phase === 'running' || snapshot.phase === 'maintaining')
  );
}

export function formatPhaseLabel(
  phase: RunPhase | string | undefined,
  desktop: boolean,
): string {
  switch (phase) {
    case 'idle':
      return 'Ready';
    case 'running':
      return desktop ? 'Working' : 'Working on your host';
    case 'awaiting_approval':
      return 'Waiting for approval';
    case 'maintaining':
      return 'Answer saved · updating memory';
    case 'complete':
      return 'Answer saved';
    case 'paused':
      return 'Paused · history saved';
    case 'failed':
      return 'Stopped · inspect history';
    default:
      return 'Ready';
  }
}

export function computeEffectivePhaseText(params: {
  archived?: boolean;
  queuedPrompt?: string;
  posting?: boolean;
  phase?: RunPhase | string;
  /** Whether the chat still has an unfinished turn to continue. */
  pending?: boolean;
  desktop: boolean;
}): string {
  if (params.archived) return 'Archived · restore this chat to continue';
  if (params.queuedPrompt) return 'Queued · sends after compaction';
  if (params.posting) return 'Saving your request…';
  if (params.phase === 'paused' && params.pending === false) return 'Ready';
  return formatPhaseLabel(params.phase, params.desktop);
}
