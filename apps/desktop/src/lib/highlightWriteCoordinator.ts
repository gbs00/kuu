import type { HighlightItem, UpdateHighlightInput } from "@kuu/shared";
import { platform } from "../adapters/platform";

export type HighlightWriteSource = "highlights" | "reader";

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
      submittedNote?: string;
      draftRevisionAtSubmit?: number;
      source: HighlightWriteSource;
    }
  | {
      type: "deleted";
      id: string;
      articleId: string | null;
      deleted: boolean;
      source: HighlightWriteSource;
    }
  | {
      type: "article-deleted";
      articleId: string;
    }
  | {
      type: "error";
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
  draftRevisionAtSubmit?: number;
}

export interface HighlightWriteCoordinator {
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
    meta?: UpdateHighlightMeta
  ) => Promise<HighlightItem>;
  deleteHighlight: (
    id: string,
    opts: { articleId?: string | null; source: HighlightWriteSource }
  ) => Promise<boolean>;
  notifyArticleDeleted: (articleId: string) => void;
  subscribe: (listener: (event: HighlightWriteEvent) => void) => () => void;
}

export function createHighlightWriteCoordinator(): HighlightWriteCoordinator {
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
      meta?: UpdateHighlightMeta
    ): Promise<HighlightItem> => {
      if (inFlightSaves.has(input.id)) {
        throw new Error("该高亮正在保存批注，请稍候完成后再操作。");
      }
      if (inFlightDeletes.has(input.id)) {
        throw new Error("该高亮正在删除中，无法修改。");
      }

      const promise = platform.updateHighlight(input);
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
        writeEpoch += 1;
        inFlightSaves.delete(input.id);
        emitState();
        emit({
          type: "updated",
          id: input.id,
          item: updated,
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
          id: input.id,
          source,
          message,
        });
        throw err;
      }
    },

    deleteHighlight: async (
      id: string,
      opts: { articleId?: string | null; source: HighlightWriteSource }
    ): Promise<boolean> => {
      if (inFlightSaves.has(id)) {
        throw new Error("该高亮正在保存批注，请稍候完成后再删除。");
      }
      const existing = inFlightDeletes.get(id);
      if (existing) {
        return existing;
      }

      const promise = (async () => {
        try {
          const deleted = await platform.deleteHighlight(id);
          writeEpoch += 1;
          inFlightDeletes.delete(id);
          emitState();
          emit({
            type: "deleted",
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

    notifyArticleDeleted: (articleId: string) => {
      writeEpoch += 1;
      emit({ type: "article-deleted", articleId });
    },

    subscribe: (listener: (event: HighlightWriteEvent) => void) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}
