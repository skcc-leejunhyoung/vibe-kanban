import { act } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { installDomlessReact } from '@/shared/lib/electric/electricTestKit';
import { CreateModeProvider } from './CreateModeProvider';
import { useCreateMode, type CreateModeContextValue } from './useCreateMode';

const env = vi.hoisted(() => ({
  host: 'host-a',
  draft: null as string | null,
  pending: true,
  error: null as string | null,
  configError: false,
  update: vi.fn(),
  reload: vi.fn(),
  reads: vi.fn(),
  lists: vi.fn(),
}));
vi.mock('@/shared/providers/HostIdProvider', () => ({
  useHostId: () => env.host,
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
  useScratch: (type: string, id: string) => {
    env.reads(env.host, type, id);
    return {
      scratch:
        env.draft === null
          ? null
          : { payload: { type, data: { message: env.draft } } },
      isLoading: env.pending,
      error: env.error,
      updateScratch: env.update,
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
  form = useCreateMode();
  return null;
}
const render = (draftId = 'draft') =>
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
  expect(env.update).toHaveBeenLastCalledWith({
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
