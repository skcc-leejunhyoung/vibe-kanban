import { useCallback, useMemo, useRef } from 'react';
import type { Diff, PatchType } from 'shared/types';
import { useJsonPatchWsStream } from '@/shared/hooks/useJsonPatchWsStream';
import { useHostId } from '@/shared/providers/HostIdProvider';
import {
  initialDiffHoldState,
  selectHeldDiffs,
} from '@/shared/hooks/diffStreamHold';

interface RepoDiffEntries {
  [filePath: string]: PatchType;
}

interface DiffEntries {
  [repoName: string]: RepoDiffEntries;
}

type DiffStreamEvent = {
  entries: DiffEntries;
};

interface UseDiffStreamResult {
  diffs: Diff[];
  error: string | null;
  isInitialized: boolean;
}

/**
 * The workspace's changed files with line counts, but WITHOUT file contents
 * (`contentOmitted`). Every open workspace holds this stream, and both sides of
 * every changed file can reach 100MB+ on a large branch, which gets the page
 * killed for memory on WebKit. Read a shown file through `useFileDiff`.
 */
export const useDiffStream = (
  workspaceId: string | null,
  enabled: boolean
): UseDiffStreamResult => {
  const hostId = useHostId();
  const endpoint = (() => {
    if (!workspaceId) return undefined;
    const apiBasePath = hostId ? `/api/host/${hostId}` : '/api';
    return `${apiBasePath}/workspaces/${workspaceId}/git/diff/ws?stats_only=true`;
  })();

  const initialData = useCallback(
    (): DiffStreamEvent => ({
      entries: {},
    }),
    []
  );

  const { data, error, isInitialized } = useJsonPatchWsStream<DiffStreamEvent>(
    endpoint,
    enabled && !!workspaceId,
    initialData
    // No need for injectInitialEntry or deduplicatePatches for diffs.
    // Deliberately NOT snapshot-cached: unlike the workspaces/exec-process
    // streams, the diff stream has no root-level replace (per-repo ops only)
    // and an empty stream (deleted worktree) never sends Ready — a cached
    // snapshot could show phantom diffs with nothing to supersede them.
  );

  const derivedDiffs = useMemo(() => {
    return Object.values(data?.entries ?? {})
      .flatMap((repoEntries) => Object.values(repoEntries ?? {}))
      .filter(
        (entry): entry is Extract<PatchType, { type: 'DIFF' }> =>
          entry?.type === 'DIFF'
      )
      .map((entry) => entry.content);
  }, [data?.entries]);

  // Hold the last snapshot by stable reference across reconnect gaps so the
  // Changes view doesn't collapse+refill when the socket drops. State lives in
  // a ref; the pure selector decides what to serve and what to carry forward.
  const holdRef = useRef(initialDiffHoldState(workspaceId));
  const { diffs, state } = selectHeldDiffs(holdRef.current, {
    workspaceId,
    isInitialized,
    derived: derivedDiffs,
  });
  holdRef.current = state;

  return { diffs, error, isInitialized };
};
