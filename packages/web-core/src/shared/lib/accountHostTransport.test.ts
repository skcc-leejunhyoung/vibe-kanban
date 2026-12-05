import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { queryClient } from '@/shared/lib/queryClient';
const mocks = vi.hoisted(() => ({
  resolve: vi.fn(),
  send: vi.fn(),
  account: vi.fn(),
  cleanup: vi.fn(),
}));
vi.mock('@/shared/lib/accountHostConnection', () => ({
  resolveAccountHostConnection: mocks.resolve,
  accountHost: mocks.account,
  watchAccountConnectionCleanup: mocks.cleanup,
}));
vi.mock('@/shared/lib/relay/http', () => ({
  sendRelayHostRequest: mocks.send,
}));
vi.mock('@/shared/lib/relay/signing', () => ({
  normalizeRequestBody: async (body: BodyInit) => ({
    body,
    bodyBytes: new Uint8Array(),
    contentType: null,
  }),
  buildRelaySignature: vi.fn(),
  appendSignatureToPath: vi.fn(),
}));
vi.mock('@/shared/lib/relay/ws', () => ({
  createRelaySignedWebSocket: vi.fn(),
  createRelayWsSigningContext: vi.fn(),
}));
import {
  requestAccountHost,
  resolveLocalAccountTarget,
  resetLocalSelfHost,
} from './accountHostTransport';
beforeEach(() => {
  mocks.resolve.mockResolvedValue({ sessionId: 'one' });
  mocks.cleanup.mockReturnValue(vi.fn());
  mocks.account.mockResolvedValue({ auth_mode: 'account' });
});
afterEach(() => {
  vi.restoreAllMocks();
  vi.clearAllMocks();
  vi.unstubAllGlobals();
  resetLocalSelfHost();
});
describe('account transport', () => {
  it.each(['POST', 'PUT', 'PATCH', 'DELETE'])(
    'never replays a %s after an ambiguous authentication failure',
    async (method) => {
      mocks.send.mockResolvedValue(
        new Response('unknown outcome', { status: 401 })
      );
      const response = await requestAccountHost('host', '/api/workspaces', {
        method,
        body: 'command',
      });
      expect(response.status).toBe(401);
      expect(mocks.send).toHaveBeenCalledOnce();
      expect(mocks.resolve).toHaveBeenCalledOnce();
    }
  );
  it('surfaces an unknown write result and does not resend after a dropped response', async () => {
    mocks.send.mockRejectedValueOnce(new TypeError('network dropped'));
    await expect(
      requestAccountHost('host', '/api/workspaces', {
        method: 'POST',
        body: 'command',
      })
    ).rejects.toMatchObject({ code: 'HOST_WRITE_OUTCOME_UNKNOWN' });
    expect(mocks.send).toHaveBeenCalledOnce();
  });
  it('retries only a safe read after fresh approval', async () => {
    mocks.send
      .mockResolvedValueOnce(new Response(null, { status: 401 }))
      .mockResolvedValueOnce(new Response('ok'));
    expect(
      await (await requestAccountHost('host', '/api/workspaces')).text()
    ).toBe('ok');
    expect(mocks.resolve).toHaveBeenLastCalledWith('host', true);
  });
  it('reconciles a write whose response body is interrupted after headers arrive', async () => {
    const invalidate = vi
      .spyOn(queryClient, 'invalidateQueries')
      .mockResolvedValue();
    mocks.send.mockResolvedValueOnce(
      new Response(
        new ReadableStream({
          pull(controller) {
            controller.error(new TypeError('connection closed after headers'));
          },
        })
      )
    );
    const response = await requestAccountHost('host', '/api/workspaces', {
      method: 'POST',
      body: 'command',
    });
    await expect(response.json()).rejects.toMatchObject({
      code: 'HOST_WRITE_OUTCOME_UNKNOWN',
    });
    expect(invalidate).toHaveBeenCalledOnce();
    expect(mocks.send).toHaveBeenCalledOnce();
  });
  it.each([
    [
      '/api/scratch/DRAFT_WORKSPACE/example/stream/ws',
      '/api/scratch/DRAFT_WORKSPACE/example/stream/sse',
    ],
    [
      '/api/agents/discovered-options/ws?executor=CODEX',
      '/api/agents/discovered-options/sse?executor=CODEX',
    ],
    [
      '/api/workspaces/streams/ws?archived=true',
      '/api/workspaces/streams/sse?archived=true',
    ],
    ['/api/approvals/stream/ws', '/api/approvals/stream/sse'],
    [
      '/api/workspaces/example/git/diff/ws?stats_only=true',
      '/api/workspaces/example/git/diff/sse?stats_only=true',
    ],
  ])(
    'reads %s by signed SSE even on a plain HTTP page',
    async (path, ssePath) => {
      const { openLocalApiStream } = await import('./localApiTransport');
      vi.stubGlobal('location', { protocol: 'http:' });
      vi.stubGlobal(
        'fetch',
        vi
          .fn()
          .mockResolvedValue(
            new Response(JSON.stringify({ data: { host_id: 'self' } }))
          )
      );
      mocks.send.mockResolvedValue(
        new Response('event: ready\ndata: true\n\n')
      );
      const socket = await openLocalApiStream(path, {
        hostScope: 'explicit',
        hostId: 'other',
      });
      await vi.waitFor(() => expect(mocks.send).toHaveBeenCalledOnce());
      expect(mocks.resolve).toHaveBeenCalledWith('other');
      expect(mocks.send.mock.calls[0][1]).toMatchObject({
        method: 'GET',
        normalizedPath: ssePath,
        requestInit: { headers: { Accept: 'text/event-stream' } },
      });
      socket.close();
    }
  );
  it('rejects an already cancelled direct read or bidirectional socket before opening it', async () => {
    const { openLocalApiStream, openLocalApiWebSocket } = await import(
      './localApiTransport'
    );
    const native = vi.fn();
    vi.stubGlobal('WebSocket', native);
    const options = { signal: AbortSignal.abort(), hostScope: 'none' as const };
    for (const open of [openLocalApiStream, openLocalApiWebSocket]) {
      await expect(open('/api/example/ws', options)).rejects.toMatchObject({
        name: 'AbortError',
      });
    }
    expect(native).not.toHaveBeenCalled();
  });

  it('keeps the local self alias independent of central availability and uses direct account transport for another host', async () => {
    vi.stubGlobal(
      'fetch',
      vi
        .fn()
        .mockResolvedValue(
          new Response(JSON.stringify({ data: { host_id: 'self' } }))
        )
    );
    expect(
      await resolveLocalAccountTarget('/api/host/self/workspaces')
    ).toBeNull();
    expect(mocks.account).not.toHaveBeenCalled();
    expect(
      await resolveLocalAccountTarget('/api/host/other/workspaces')
    ).toEqual({ host: 'other', path: '/api/workspaces' });
  });
});
