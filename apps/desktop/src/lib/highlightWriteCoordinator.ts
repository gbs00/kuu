import { trimNote } from "./articleDisplay";
import type { HighlightItem, UpdateHighlightInput } from "@kuu/shared";
import { platform } from "../adapters/platform";

export type HighlightWriteSource = "highlights" | "reader";

export type DeleteDraft = Readonly<{ session: string; revision: number; text: string }>;
interface DeleteOptions {
  generation: string;
  articleId?: string | null;
  source: HighlightWriteSource;
  draft?: DeleteDraft;
}

export type HighlightWriteEvent =
  | {
      type: "state";
      savingIds: ReadonlySet<string>;
      deletingIds: ReadonlySet<string>;
    }
  | {
      type: "updated";
      id: string;
      item: HighlightItem;
      session?: string;
      submittedNote?: string;
      draftRevisionAtSubmit?: number;
      source: HighlightWriteSource;
    }
  | {
      type: "deleted";
      generation: string;
      id: string;
      articleId: string | null;
      deleted: boolean;
      draft?: DeleteDraft;
      source: HighlightWriteSource;
    }
  | {
      type: "article-deleted";
      generation: string;
      articleId: string;
    }
  | {
      type: "error";
      articleId?: string | null;
      generation?: string;
      op: "update" | "delete";
      id: string;
      source: HighlightWriteSource;
      message: string;
    };

export interface InFlightHighlightSave {
  id: string;
  submittedNote?: string;
  draftRevisionAtSubmit?: number;
  source: HighlightWriteSource;
  promise: Promise<HighlightItem>;
}

export interface UpdateHighlightMeta {
  generation: string;
  articleId: string;
  session?: string;
  authorizedSave?: boolean;
  draftRevisionAtSubmit?: number;
}

export interface HighlightWriteCoordinator {
  guardArticle: (id: string) => () => void;
  getWriteEpoch: () => number;
  bumpWriteEpoch: () => number;
  nextDraftRevision: () => number;
  getSavingIds: () => Set<string>;
  getDeletingIds: () => Set<string>;
  isSaving: (id: string) => boolean;
  isDeleting: (id: string) => boolean;
  isBusy: (id: string) => boolean;
  getInFlightSave: (id: string) => InFlightHighlightSave | undefined;
  updateHighlight: (
    input: UpdateHighlightInput,
    source: HighlightWriteSource,
    meta: UpdateHighlightMeta
  ) => Promise<HighlightItem>;
  deleteHighlight: (
    id: string,
    opts: DeleteOptions
  ) => Promise<boolean>;
  notifyArticleDeleted: (articleId: string, generation: string) => void;
  subscribe: (listener: (event: HighlightWriteEvent) => void) => () => void;
}

export function createHighlightWriteCoordinator(): HighlightWriteCoordinator {
  const locked = new Set<string>();
  let writeEpoch = 0;
  let draftRevisionSeq = 0;
  const inFlightSaves = new Map<string, InFlightHighlightSave>();
  const inFlightDeletes = new Map<string, Promise<boolean>>();
  const listeners = new Set<(event: HighlightWriteEvent) => void>();

  const emit = (event: HighlightWriteEvent) => {
    for (const listener of Array.from(listeners)) {
      listener(event);
    }
  };

  const emitState = () => {
    emit({
      type: "state",
      savingIds: new Set(inFlightSaves.keys()),
      deletingIds: new Set(inFlightDeletes.keys()),
    });
  };

  return {
    guardArticle: (id) => {
      locked.add(id);
      return () => {
        locked.delete(id);
      };
    },
    getWriteEpoch: () => writeEpoch,
    bumpWriteEpoch: () => {
      writeEpoch += 1;
      return writeEpoch;
    },
    nextDraftRevision: () => {
      draftRevisionSeq += 1;
      return draftRevisionSeq;
    },
    getSavingIds: () => new Set(inFlightSaves.keys()),
    getDeletingIds: () => new Set(inFlightDeletes.keys()),
    isSaving: (id: string) => inFlightSaves.has(id),
    isDeleting: (id: string) => inFlightDeletes.has(id),
    isBusy: (id: string) => inFlightSaves.has(id) || inFlightDeletes.has(id),
    getInFlightSave: (id: string) => inFlightSaves.get(id),

    updateHighlight: async (
      input: UpdateHighlightInput,
      source: HighlightWriteSource,
      meta: UpdateHighlightMeta
    ): Promise<HighlightItem> => {
      if (locked.has(meta.articleId) && !meta.authorizedSave)
        throw new Error("正在处理文章，请稍候");
      if (inFlightSaves.has(input.id)) {
        throw new Error("该高亮正在保存批注，请稍候完成后再操作。");
      }
      if (inFlightDeletes.has(input.id)) {
        throw new Error("该高亮正在删除中，无法修改。");
      }

      const promise = platform.updateHighlight(input, meta.generation);
      inFlightSaves.set(input.id, {
        id: input.id,
        submittedNote: input.note,
        draftRevisionAtSubmit: meta?.draftRevisionAtSubmit,
        source,
        promise,
      });
      emitState();

      try {
        const updated = await promise;
        if (
          updated.id !== input.id ||
          updated.articleId !== meta.articleId ||
          updated.trashGeneration !== meta.generation ||
          (input.note !== undefined && updated.note !== trimNote(input.note))
        )
          throw new Error("批注保存结果发生变化，请核对后重试。");
        writeEpoch += 1;
        inFlightSaves.delete(input.id);
        emitState();
        emit({
          type: "updated",
          id: input.id,
          item: updated,
          session: meta.session,
          submittedNote: input.note,
          draftRevisionAtSubmit: meta?.draftRevisionAtSubmit,
          source,
        });
        return updated;
      } catch (err) {
        inFlightSaves.delete(input.id);
        emitState();
        const message = err instanceof Error ? err.message : String(err);
        emit({
          type: "error",
          op: "update",
          generation: meta.generation,
          articleId: meta.articleId,
          id: input.id,
          source,
          message,
        });
        throw err;
      }
    },

    deleteHighlight: async (
      id: string,
      opts: DeleteOptions
    ): Promise<boolean> => {
      if (opts.articleId && locked.has(opts.articleId)) throw new Error("正在处理文章，请稍候");
      if (inFlightSaves.has(id)) {
        throw new Error("该高亮正在保存批注，请稍候完成后再删除。");
      }
      const existing = inFlightDeletes.get(id);
      if (existing) {
        return existing;
      }

      const draft = opts.draft && { ...opts.draft };
      const promise = (async () => {
        try {
          const deleted = await platform.deleteHighlight(id, opts.generation);
          if (!deleted) throw new Error("NotFound");
          writeEpoch += 1;
          inFlightDeletes.delete(id);
          emitState();
          emit({
            type: "deleted",
            draft,
            generation: opts.generation,
            id,
            articleId: opts.articleId ?? null,
            deleted,
            source: opts.source,
          });
          return deleted;
        } catch (err) {
          inFlightDeletes.delete(id);
          emitState();
          const message = err instanceof Error ? err.message : String(err);
          emit({
            type: "error",
            op: "delete",
            generation: opts.generation,
            articleId: opts.articleId,
            id,
            source: opts.source,
            message,
          });
          throw err;
        }
      })();

      inFlightDeletes.set(id, promise);
      emitState();
      return promise;
    },

    notifyArticleDeleted: (articleId: string, generation: string) => {
      writeEpoch += 1;
      emit({ type: "article-deleted", articleId, generation });
    },

    subscribe: (listener: (event: HighlightWriteEvent) => void) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}
