import { act, useEffect } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { installDomlessReact } from '@/shared/lib/electric/electricTestKit';
import { CreateModeProvider } from './CreateModeProvider';
import { DEFAULT_WORKSPACE_CREATE_DRAFT_ID } from '@/shared/lib/workspaceCreateState';
import { useCreateMode, type CreateModeContextValue } from './useCreateMode';

const env = vi.hoisted(() => ({
  host: 'host-a',
  draft: null as string | null,
  pending: true,
  error: null as string | null,
  configError: false,
  update: vi.fn(),
  reload: vi.fn(),
  retry: vi.fn(),
  remove: vi.fn(),
  mounts: vi.fn(),
  reads: vi.fn(),
  lists: vi.fn(),
}));
vi.mock('@/shared/providers/HostIdProvider', () => ({
  useHostId: () => env.host,
}));
vi.mock('@/shared/hooks/auth/useAuth', () => ({
  useAuth: () => ({ userId: 'test-user' }),
}));
vi.mock('@/shared/hooks/useAppRuntime', () => ({
  useAppRuntime: () => 'local',
}));
vi.mock('@/shared/hooks/useUserSystem', () => ({
  useUserSystem: () => ({
    profiles: env.configError ? null : {},
    config: null,
    loading: false,
    configError: env.configError,
    reloadSystem: env.reload,
  }),
}));
vi.mock('@/shared/hooks/useScratch', () => ({
  useScratch: (type: string, id: string, { enabled }: { enabled: boolean }) => {
    const host = env.host;
    if (enabled) env.reads(host, type, id);
    return {
      scratch:
        env.draft === null
          ? null
          : { payload: { type, data: { message: env.draft } } },
      isLoading: !enabled || env.pending,
      error: env.error,
      updateScratch: (update: unknown) => env.update(host, id, update),
      deleteScratch: () => env.remove(host, id),
      retry: env.retry,
    };
  },
}));
vi.mock('@/shared/hooks/useWorkspaces', () => ({
  useWorkspaces: (enabled: boolean) => {
    env.lists(enabled);
    return {
      workspaces: [],
      archivedWorkspaces: [],
      isLoading: false,
      isArchivedLoading: false,
    };
  },
}));
vi.mock('@/shared/hooks/useWorkspaceCreateDefaults', () => ({
  useWorkspaceCreateDefaults: () => ({
    preferredRepos: [],
    preferredExecutorConfig: null,
    hasResolvedPreferredRepos: true,
  }),
}));
vi.mock('@/shared/hooks/useUserContext', () => ({
  useUserContext: () => ({ workspaces: [], isLoading: false }),
}));
vi.mock('@/shared/integrations/electric/hooks', () => ({
  useShape: () => ({ data: [] }),
}));

let dom: ReturnType<typeof installDomlessReact>;
let form: CreateModeContextValue;
function Probe() {
  useEffect(() => {
    env.mounts();
  }, []);
  form = useCreateMode();
  return null;
}
const render = (draftId: string | null = 'draft') =>
  dom.render(
    <CreateModeProvider draftId={draftId}>
      <Probe />
    </CreateModeProvider>
  );
beforeEach(() => {
  vi.useFakeTimers();
  dom = installDomlessReact();
  Object.assign(env, {
    host: 'host-a',
    draft: null,
    pending: true,
    error: null,
    configError: false,
  });
  vi.clearAllMocks();
});
afterEach(async () => {
  await dom.unmount();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});
it('waits for the draft, retries the same read and keeps edits across reconnects', async () => {
  await render();
  await act(() => vi.advanceTimersByTime(5000));
  expect(form.hasInitialValue).toBe(false);
  expect(env.lists).not.toHaveBeenCalledWith(true);
  env.pending = false;
  env.error = 'Connection failed';
  await render();
  expect(form.initializationError).toBe('draft');
  expect(env.update).not.toHaveBeenCalled();
  await act(() => form.retryInitialization());
  expect(env.mounts).toHaveBeenCalledTimes(1);
  expect(env.retry).toHaveBeenCalledTimes(1);
  expect(env.reads).toHaveBeenLastCalledWith(
    'host-a',
    'DRAFT_WORKSPACE',
    'draft'
  );
  env.error = null;
  env.draft = 'saved text';
  await render();
  expect(form.message).toBe('saved text');
  await act(() => form.setMessage('edited text'));
  env.pending = true;
  env.draft = null;
  await render();
  env.pending = false;
  env.draft = 'older text';
  await render();
  expect(form.message).toBe('edited text');
  await act(() => vi.advanceTimersByTime(500));
  expect(env.update).toHaveBeenLastCalledWith('host-a', 'draft', {
    payload: {
      type: 'DRAFT_WORKSPACE',
      data: expect.objectContaining({ message: 'edited text' }),
    },
  });
});
it('clears the old form on a host switch and only initializes an empty draft after a successful read', async () => {
  env.draft = 'first host only';
  env.pending = false;
  await render();
  expect(form.message).toBe(env.draft);
  await act(async () => vi.advanceTimersByTimeAsync(500));
  env.update.mockClear();
  env.host = 'host-b';
  env.pending = true;
  env.draft = null;
  env.configError = true;
  await render();
  expect(form.hasInitialValue).toBe(false);
  expect(form.message).toBe('');
  expect(form.initializationError).toBe('profiles');
  await act(() => form.retryInitialization());
  expect(env.reload).toHaveBeenCalledOnce();
  env.configError = false;
  env.pending = false;
  await render();
  expect(form.hasInitialValue).toBe(true);
  expect(form.message).toBe('');
  await act(() => vi.advanceTimersByTime(500));
  expect(env.update).not.toHaveBeenCalled();
});

it('flushes the last edit to its original host and waits for that write on a fast reopen', async () => {
  env.pending = false;
  env.draft = 'saved';
  await render();
  await act(async () => form.setMessage('last edit'));
  await act(async () => vi.advanceTimersByTimeAsync(499));
  const put = Promise.withResolvers<void>();
  env.update.mockImplementationOnce(async () => {
    await put.promise;
    env.draft = 'last edit';
  });
  env.host = 'host-b';
  await render('other');
  expect(env.update).toHaveBeenCalledWith('host-a', 'draft', {
    payload: {
      type: 'DRAFT_WORKSPACE',
      data: expect.objectContaining({ message: 'last edit' }),
    },
  });
  env.host = 'host-a';
  env.reads.mockClear();
  await render();
  expect(form.hasInitialValue).toBe(false);
  expect(env.reads).not.toHaveBeenCalled();
  await act(async () => put.resolve());
  expect(form.message).toBe('last edit');
});

it('orders a successful create cleanup after the pending save and does not recreate the draft', async () => {
  env.pending = false;
  env.draft = 'saved';
  await render();
  await act(async () => form.setMessage('latest'));
  const put = Promise.withResolvers<void>();
  env.update.mockReturnValueOnce(put.promise);
  let cleared!: Promise<void>;
  await act(async () => {
    cleared = form.clearDraft();
  });
  expect(env.update).toHaveBeenCalledTimes(1);
  expect(env.remove).not.toHaveBeenCalled();
  await act(async () => {
    put.resolve();
    await cleared;
  });
  expect(env.remove).toHaveBeenCalledWith('host-a', 'draft');
  await act(async () => vi.advanceTimersByTimeAsync(1000));
  expect(env.update).toHaveBeenCalledTimes(1);
});

it('recovers an edit after a failed final save only for the same draft', async () => {
  env.pending = false;
  env.draft = 'saved';
  await render('recovery');
  await act(async () => form.setMessage('recover me'));
  env.update.mockRejectedValueOnce(new Error('offline'));
  await dom.render(null);
  await render('another');
  expect(form.message).toBe('saved');
  await render('recovery');
  expect(form.message).toBe('recover me');
});

it('persists a branch selection on an otherwise empty draft', async () => {
  env.pending = false;
  await render();
  await act(async () =>
    form.setWorkingBranch({ mode: 'new', name: 'example' })
  );
  await dom.render(null);
  expect(env.update).toHaveBeenCalledWith('host-a', 'draft', {
    payload: {
      type: 'DRAFT_WORKSPACE',
      data: expect.objectContaining({
        working_branch: { mode: 'new', name: 'example' },
      }),
    },
  });
});

it('keeps edits when the same default draft is addressed by its explicit ID', async () => {
  env.pending = false;
  await render(null);
  await act(() => form.setMessage('editing'));
  await render(DEFAULT_WORKSPACE_CREATE_DRAFT_ID);
  expect(form.message).toBe('editing');
  expect(env.mounts).toHaveBeenCalledTimes(1);
});
