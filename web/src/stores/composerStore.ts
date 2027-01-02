import { create } from 'zustand';
import type { ComposerCommentItem } from '../lib/recovery';
import type { InlineImageDraft } from '../lib/types';

export interface InlineSuggestionItem {
  label: string;
  detail: string;
  pick: () => void;
}

export interface ComposerState {
  draftsByKey: Record<string, string>;
  queuedByKey: Record<string, string>;
  postingKeys: Record<string, boolean>;
  commentsByKey: Record<string, ComposerCommentItem[]>;
  imagesByKey: Record<string, InlineImageDraft[]>;
  attachmentsByKey: Record<string, string[]>;
  promptHistory: string[];
  inlineSuggestions: InlineSuggestionItem[];
  suggestionIndex: number;

  updateDraft: (key: string, val: string) => void;
  setDraftsByKey: (
    updater: (prev: Record<string, string>) => Record<string, string>,
  ) => void;
  setQueuedByKey: (
    updater: (prev: Record<string, string>) => Record<string, string>,
  ) => void;
  setPostingKey: (key: string, posting: boolean) => void;
  setCommentsByKey: (
    updater: (
      prev: Record<string, ComposerCommentItem[]>,
    ) => Record<string, ComposerCommentItem[]>,
  ) => void;
  setImagesByKey: (
    updater: (
      prev: Record<string, InlineImageDraft[]>,
    ) => Record<string, InlineImageDraft[]>,
  ) => void;
  updateAttachments: (key: string, updater: (prev: string[]) => string[]) => void;
  pushPromptHistory: (prompt: string) => void;
  setInlineSuggestions: (items: InlineSuggestionItem[]) => void;
  setSuggestionIndex: (idx: number | ((prev: number) => number)) => void;
  resetOnDisconnect: () => void;
}

export const useComposerStore = create<ComposerState>((set) => ({
  draftsByKey: {},
  queuedByKey: {},
  postingKeys: {},
  commentsByKey: {},
  imagesByKey: {},
  attachmentsByKey: {},
  promptHistory: [],
  inlineSuggestions: [],
  suggestionIndex: 0,

  updateDraft: (key, val) =>
    set((s) => {
      const nextDrafts = { ...s.draftsByKey };
      if (!val) {
        delete nextDrafts[key];
      } else {
        nextDrafts[key] = val;
      }

      let nextQueued = s.queuedByKey;
      if (key in s.queuedByKey) {
        nextQueued = { ...s.queuedByKey };
        if (!val.trim()) delete nextQueued[key];
        else nextQueued[key] = val;
      }

      return { draftsByKey: nextDrafts, queuedByKey: nextQueued };
    }),

  setDraftsByKey: (updater) =>
    set((s) => ({ draftsByKey: updater(s.draftsByKey) })),
  setQueuedByKey: (updater) =>
    set((s) => ({ queuedByKey: updater(s.queuedByKey) })),

  setPostingKey: (key, posting) =>
    set((s) => {
      const next = { ...s.postingKeys };
      if (posting) next[key] = true;
      else delete next[key];
      return { postingKeys: next };
    }),

  setCommentsByKey: (updater) =>
    set((s) => ({ commentsByKey: updater(s.commentsByKey) })),
  setImagesByKey: (updater) =>
    set((s) => ({ imagesByKey: updater(s.imagesByKey) })),

  updateAttachments: (key, updater) =>
    set((s) => {
      const nextList = updater(s.attachmentsByKey[key] ?? []);
      if (nextList.length === 0) {
        if (!(key in s.attachmentsByKey)) return s;
        const copy = { ...s.attachmentsByKey };
        delete copy[key];
        return { attachmentsByKey: copy };
      }
      return { attachmentsByKey: { ...s.attachmentsByKey, [key]: nextList } };
    }),

  pushPromptHistory: (prompt) =>
    set((s) => {
      const trimmed = prompt.trim();
      if (!trimmed || s.promptHistory.at(-1) === trimmed) return s;
      return { promptHistory: [...s.promptHistory.slice(-49), trimmed] };
    }),

  setInlineSuggestions: (inlineSuggestions) => set({ inlineSuggestions }),
  setSuggestionIndex: (idx) =>
    set((s) => ({
      suggestionIndex:
        typeof idx === 'function' ? idx(s.suggestionIndex) : idx,
    })),

  resetOnDisconnect: () =>
    set({
      draftsByKey: {},
      queuedByKey: {},
      postingKeys: {},
      commentsByKey: {},
      imagesByKey: {},
      attachmentsByKey: {},
      inlineSuggestions: [],
      suggestionIndex: 0,
    }),
}));
