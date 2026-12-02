import { expect, it, vi } from 'vitest';
import {
  pendingDraftWrite,
  resetWorkspaceDraftWrites,
  workspaceDraftSignal,
  writeWorkspaceDraft,
} from './workspaceDraftWrites';

it('cancels pending draft writes when the account changes', async () => {
  const key = 'synthetic-draft';
  const signal = workspaceDraftSignal();
  let finish!: () => void;
  const active = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const first = writeWorkspaceDraft(key, null, signal, () => active);
  await Promise.resolve();
  await Promise.resolve();
  const write = vi.fn(async () => {});
  const queued = writeWorkspaceDraft(key, null, signal, write);
  resetWorkspaceDraftWrites();
  expect(signal.aborted).toBe(true);
  expect(pendingDraftWrite(key)).toBeUndefined();
  finish();
  await first;
  await expect(queued).rejects.toMatchObject({ name: 'AbortError' });
  expect(write).not.toHaveBeenCalled();
  await writeWorkspaceDraft(key, null, workspaceDraftSignal(), write);
  expect(write).toHaveBeenCalledOnce();
});
