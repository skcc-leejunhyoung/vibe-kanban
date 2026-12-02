import { useCallback } from 'react';
import { useJsonPatchWsStream } from '@/shared/hooks/useJsonPatchWsStream';
import { useAppRuntime } from '@/shared/hooks/useAppRuntime';
import { useLocalStorageScratch } from '@/shared/hooks/useLocalStorageScratch';
import { scratchApi } from '@/shared/lib/api';
import { ScratchType, type Scratch, type UpdateScratch } from 'shared/types';
import { useAuth } from '@/shared/hooks/auth/useAuth';
import { useHostId } from '@/shared/providers/HostIdProvider';

type ScratchState = {
  scratch?: Scratch | null;
};

export interface UseScratchResult {
  scratch: Scratch | null;
  isLoading: boolean;
  isConnected: boolean;
  error: string | null;
  retry: () => void;
  updateScratch: (update: UpdateScratch, signal?: AbortSignal) => Promise<void>;
  deleteScratch: (signal?: AbortSignal) => Promise<void>;
}

interface UseScratchOptions {
  /** Whether to enable the scratch connection. Defaults to true. */
  enabled?: boolean;
  /**
   * The host that keeps this scratch, when it is not the one this hook is
   * rendered under: a draft about account data (a cloud issue's comment)
   * belongs with this machine (`null`), not with whichever host the pane
   * showing it is on.
   */
  hostId?: string | null;
}

/**
 * Runtime-aware scratch storage hook.
 *
 * - Local runtime: streams a single scratch item via WebSocket (JSON Patch)
 *   backed by the server-side SQLite scratch table.
 * - Remote runtime: persists scratch data in localStorage for the stable
 *   cloud domain (cloud.vibekanban.com).
 */
export const useScratch = (
  scratchType: ScratchType,
  id: string,
  options?: UseScratchOptions
): UseScratchResult => {
  const runtime = useAppRuntime();
  const { userId } = useAuth();
  const isRemote = runtime === 'remote';
  // The stream below reads from this host (the pane's, or this machine's at
  // the app root). Writes must go to the same place: left to the transport's
  // ambient host they would follow the focused pane instead, saving one
  // host's scratch — app-wide UI preferences included — into another's.
  const contextHostId = useHostId();
  const hostId = options?.hostId !== undefined ? options.hostId : contextHostId;

  // --- localStorage path (remote-web) ---
  const localResult = useLocalStorageScratch(userId, scratchType, id, {
    enabled: isRemote && (options?.enabled ?? true),
  });

  // --- WebSocket/API path (local-web) ---
  const serverEnabled =
    !isRemote && (options?.enabled ?? true) && id.length > 0;
  const endpoint = serverEnabled
    ? scratchApi.getStreamUrl(scratchType, id)
    : undefined;

  const initialData = useCallback((): ScratchState => ({}), []);

  const isWorkspaceDraft = scratchType === ScratchType.DRAFT_WORKSPACE;
  const {
    data,
    isConnected,
    isInitialized,
    error: streamError,
    reconcile,
  } = useJsonPatchWsStream<ScratchState>(endpoint, serverEnabled, initialData, {
    targetHostId: hostId,
    reportInitialFailure: isWorkspaceDraft,
  });

  // Treat deleted scratches as null
  const rawScratch = data?.scratch as (Scratch & { deleted?: boolean }) | null;
  const scratch = rawScratch?.deleted ? null : rawScratch;

  const updateScratch = useCallback(
    async (update: UpdateScratch, signal?: AbortSignal) => {
      await scratchApi.update(scratchType, id, update, hostId, signal);
    },
    [scratchType, id, hostId]
  );

  const deleteScratch = useCallback(
    async (signal?: AbortSignal) => {
      await scratchApi.delete(scratchType, id, hostId, signal);
    },
    [scratchType, id, hostId]
  );

  // Only an explicit null in the server snapshot confirms a missing draft.
  const error =
    streamError ??
    (isWorkspaceDraft && isInitialized && data?.scratch === undefined
      ? 'Draft snapshot missing'
      : null);
  const isLoading = !isInitialized && !error;

  return isRemote
    ? localResult
    : {
        retry: reconcile,
        scratch: scratch ?? null,
        isLoading,
        isConnected,
        error,
        updateScratch,
        deleteScratch,
      };
};
