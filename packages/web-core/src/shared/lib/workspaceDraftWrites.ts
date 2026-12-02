import type { DraftWorkspaceData } from 'shared/types';

// A reopened form waits for the previous form's last PUT or DELETE before it
// subscribes. Writes for different users, hosts and drafts stay independent.
const pending = new Map<string, Promise<void>>();
const unsaved = new Map<string, DraftWorkspaceData>();

let draftScope = new AbortController();

export function workspaceDraftSignal(): AbortSignal {
  return draftScope.signal;
}

export function resetWorkspaceDraftWrites(): void {
  draftScope.abort();
  draftScope = new AbortController();
  pending.clear();
  unsaved.clear();
}

export function pendingDraftWrite(key: string) {
  return pending.get(key);
}

export function unsavedDraft(key: string) {
  return unsaved.get(key);
}

export function writeWorkspaceDraft(
  key: string,
  data: DraftWorkspaceData | null,
  signal: AbortSignal,
  write: () => Promise<void>
): Promise<void> {
  if (signal.aborted) return Promise.reject(signal.reason);
  const previous = pending.get(key);
  const result = (previous ?? Promise.resolve())
    .catch(() => {})
    .then(() => {
      signal.throwIfAborted();
      return write();
    });
  pending.set(key, result);
  void result.then(
    () => {
      if (signal.aborted) return;
      unsaved.delete(key);
      if (pending.get(key) === result) pending.delete(key);
    },
    () => {
      if (signal.aborted) return;
      if (data) unsaved.set(key, data);
      if (pending.get(key) === result) pending.delete(key);
    }
  );
  return result;
}
