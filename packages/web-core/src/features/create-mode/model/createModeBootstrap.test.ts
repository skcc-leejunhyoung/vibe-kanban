import { beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError, repoApi } from '@/shared/lib/api';
import { resolveBootstrapRepos } from './createModeBootstrap';

vi.mock('@/shared/lib/api', async (original) => ({
  ...(await original<typeof import('@/shared/lib/api')>()),
  repoApi: { getById: vi.fn() },
}));

describe('resolveBootstrapRepos', () => {
  beforeEach(() => {
    vi.mocked(repoApi.getById).mockReset();
  });

  it('loads restored repositories from the selected host', async () => {
    vi.mocked(repoApi.getById).mockResolvedValue({
      id: 'repo-1',
      name: 'repo',
    } as never);

    await resolveBootstrapRepos(
      [{ repo_id: 'repo-1', target_branch: 'main' }],
      'host-1'
    );

    expect(repoApi.getById).toHaveBeenCalledWith('repo-1', 'host-1');
  });
  it('only drops a saved repo when the host confirms it is missing', async () => {
    const repos = [{ repo_id: 'missing', target_branch: 'main' }];
    vi.mocked(repoApi.getById).mockRejectedValueOnce(
      new ApiError('Missing', 404)
    );
    await expect(resolveBootstrapRepos(repos)).resolves.toEqual([]);
    vi.mocked(repoApi.getById).mockRejectedValueOnce(
      new TypeError('Connection lost')
    );
    await expect(resolveBootstrapRepos(repos)).rejects.toThrow(
      'Connection lost'
    );
  });
});
