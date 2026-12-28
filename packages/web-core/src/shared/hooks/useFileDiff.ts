import { useEffect, useRef } from 'react';
import { useQuery } from '@tanstack/react-query';
import type { Diff } from 'shared/types';
import { workspacesApi } from '@/shared/lib/api';
import { getHostRequestScopeQueryKey } from '@/shared/lib/hostRequestScope';
import { useHostId } from '@/shared/providers/HostIdProvider';

/**
 * Contents for one entry of the live diff stream, which carries only stats.
 * `entry` is the stream's own object: the stream replaces it whenever the file
 * changes, which is what refetches here.
 */
export function useFileDiff(
  workspaceId: string,
  entry: Diff | null,
  enabled: boolean
) {
  const hostId = useHostId();
  const repoId = entry?.repoId ?? null;
  const path = entry?.newPath || entry?.oldPath || '';
  const oldPath = entry?.oldPath ?? null;
  const active = enabled && !!repoId && !!path;

  const query = useQuery<Diff | null>({
    queryKey: [
      'file-diff',
      getHostRequestScopeQueryKey(hostId),
      workspaceId,
      repoId,
      path,
      oldPath,
    ],
    queryFn: () =>
      workspacesApi.getFileDiff(
        workspaceId,
        { repoId: repoId!, path, oldPath },
        hostId
      ),
    enabled: active,
    // The worktree moves on while another file is shown, so coming back to one
    // always refetches; dropping it soon keeps few files in memory.
    staleTime: 0,
    gcTime: 60_000,
  });

  const { refetch, isFetching } = query;
  const fetchedEntryRef = useRef<Diff | null>(null);
  useEffect(() => {
    if (!active || !entry) return;
    const previous = fetchedEntryRef.current;
    const isSameFile =
      !!previous &&
      previous.repoId === entry.repoId &&
      previous.newPath === entry.newPath &&
      previous.oldPath === entry.oldPath;
    // A first load in flight may have read the file before this change, and
    // refetching now would only return that same load: wait for it to finish.
    if (isSameFile && (previous === entry || isFetching)) return;
    fetchedEntryRef.current = entry;
    // Another file is a new query key and fetches by itself.
    if (isSameFile) void refetch();
  }, [active, entry, isFetching, refetch]);

  return query;
}
