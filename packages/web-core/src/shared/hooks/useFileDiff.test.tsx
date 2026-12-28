import { act } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { Diff } from 'shared/types';
import { installDomlessReact } from '@/shared/lib/electric/electricTestKit';

const getFileDiff = vi.hoisted(() => vi.fn());

vi.mock('@/shared/lib/api', () => ({ workspacesApi: { getFileDiff } }));
vi.mock('@/shared/providers/HostIdProvider', () => ({
  useHostId: () => null,
  getCurrentHostId: () => null,
}));

const { useFileDiff } = await import('./useFileDiff');

const entry = (additions: number, path = 'app/a.ts'): Diff => ({
  change: 'modified',
  oldPath: path,
  newPath: path,
  oldContent: null,
  newContent: null,
  contentOmitted: true,
  additions,
  deletions: 0,
  repoId: 'repo-1',
});
const loaded = (newContent: string): Diff => ({ ...entry(1), newContent });

let dom: ReturnType<typeof installDomlessReact>;
let queryClient: QueryClient;
let shown: Diff | null | undefined;

beforeEach(() => {
  getFileDiff.mockReset();
  dom = installDomlessReact();
  queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
});

afterEach(async () => {
  await dom.unmount();
  queryClient.clear();
  vi.unstubAllGlobals();
});

function Probe({ file }: { file: Diff }) {
  shown = useFileDiff('ws-1', file, true).data;
  return null;
}

async function render(file: Diff) {
  await dom.render(
    <QueryClientProvider client={queryClient}>
      <Probe file={file} />
    </QueryClientProvider>
  );
  await settle();
}

async function settle() {
  for (let i = 0; i < 8; i += 1) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
}

it('reads again when the stream replaces the entry of the shown file', async () => {
  getFileDiff.mockResolvedValueOnce(loaded('v1'));
  const first = entry(1);
  await render(first);
  await render(first);
  expect(getFileDiff).toHaveBeenCalledTimes(1);

  getFileDiff.mockResolvedValueOnce(loaded('v2'));
  await render(entry(1));
  expect(getFileDiff).toHaveBeenCalledTimes(2);
  expect(shown?.newContent).toBe('v2');
});

it('reads again after a first load the file changed under', async () => {
  let finishFirst = (_: Diff) => {};
  getFileDiff.mockReturnValueOnce(
    new Promise<Diff>((resolve) => (finishFirst = resolve))
  );
  await render(entry(1));

  getFileDiff.mockResolvedValueOnce(loaded('v2'));
  await render(entry(2));
  finishFirst(loaded('v1'));
  await settle();

  expect(getFileDiff).toHaveBeenCalledTimes(2);
  expect(shown?.newContent).toBe('v2');
});

it('reads another file once', async () => {
  getFileDiff.mockImplementation(async (_, file: { path: string }) =>
    loaded(file.path)
  );
  await render(entry(1));
  await render(entry(1, 'app/b.ts'));

  expect(getFileDiff).toHaveBeenCalledTimes(2);
  expect(shown?.newContent).toBe('app/b.ts');
});
