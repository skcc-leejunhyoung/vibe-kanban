import { describe, it, expect, vi } from 'vitest';
import {
  SseParser,
  sseEventToWsPayload,
  openSseAsWebSocket,
  toSseUrl,
  resolveStreamTransport,
} from './sseStream';

// A ReadableStream that emits the given text chunks then closes — stands in for
// fetch().body so the adapter can be exercised without a real network.
function bodyOf(chunks: string[]): ReadableStream<Uint8Array> {
  const encoder = new TextEncoder();
  let i = 0;
  return new ReadableStream<Uint8Array>({
    pull(controller) {
      if (i < chunks.length) {
        controller.enqueue(encoder.encode(chunks[i++]));
      } else {
        controller.close();
      }
    },
  });
}

// A ReadableStream that emits the given chunks then errors — stands in for the
// server aborting a chunked body mid-stream (what a lagged event stream does:
// the handler yields Err, axum bails out of the body, hyper never writes the
// terminating chunk).
function abortingBodyOf(chunks: string[]): ReadableStream<Uint8Array> {
  const encoder = new TextEncoder();
  let i = 0;
  return new ReadableStream<Uint8Array>({
    pull(controller) {
      if (i < chunks.length) {
        controller.enqueue(encoder.encode(chunks[i++]));
      } else {
        controller.error(new TypeError('network error'));
      }
    },
  });
}

// ---------------------------------------------------------------------------
// sseEventToWsPayload: maps a server SSE event (LogMsg::to_sse_event encoding)
// back to the exact JSON envelope the WS path produced (to_ws_message_unchecked),
// so the existing useJsonPatchWsStream / streamJsonPatchEntries message handlers
// stay byte-for-byte unchanged.
// ---------------------------------------------------------------------------
describe('sseEventToWsPayload', () => {
  it('wraps a bare json_patch array into {JsonPatch}', () => {
    expect(
      sseEventToWsPayload('json_patch', '[{"op":"add","path":"/a","value":1}]')
    ).toBe('{"JsonPatch":[{"op":"add","path":"/a","value":1}]}');
  });

  it('maps ready to the WS Ready envelope', () => {
    expect(sseEventToWsPayload('ready', '')).toBe('{"Ready":true}');
  });

  it('maps finished to the WS finished envelope', () => {
    expect(sseEventToWsPayload('finished', '')).toBe('{"finished":true}');
  });

  it('maps a transport heartbeat to the WS heartbeat envelope', () => {
    expect(sseEventToWsPayload('heartbeat', 'true')).toBe('{"heartbeat":true}');
  });

  it('maps stdout/stderr to externally-tagged enum envelopes', () => {
    expect(sseEventToWsPayload('stdout', 'hello')).toBe('{"Stdout":"hello"}');
    expect(sseEventToWsPayload('stderr', 'oops')).toBe('{"Stderr":"oops"}');
  });

  it('maps session_id / message_id / scheduled_resume', () => {
    expect(sseEventToWsPayload('session_id', 's1')).toBe('{"SessionId":"s1"}');
    expect(sseEventToWsPayload('message_id', 'm1')).toBe('{"MessageId":"m1"}');
    expect(sseEventToWsPayload('scheduled_resume', '[]')).toBe(
      '{"ScheduledResume":"[]"}'
    );
  });

  it('returns null for unknown events (keep-alive comments, etc.)', () => {
    expect(sseEventToWsPayload('bogus', 'x')).toBeNull();
  });
});

// ---------------------------------------------------------------------------
// SseParser: incremental SSE wire parser over ReadableStream text chunks.
// Implements the parts of the SSE spec we need: event/data fields, multi-line
// data, comment (keep-alive) lines, and events split across chunk boundaries.
// ---------------------------------------------------------------------------
describe('SseParser', () => {
  it('parses a single event terminated by a blank line', () => {
    const p = new SseParser();
    expect(p.feed('event: json_patch\ndata: [1,2]\n\n')).toEqual([
      { event: 'json_patch', data: '[1,2]' },
    ]);
  });

  it('defaults the event name to "message" when only data is present', () => {
    const p = new SseParser();
    expect(p.feed('data: hello\n\n')).toEqual([
      { event: 'message', data: 'hello' },
    ]);
  });

  it('joins multi-line data with newlines', () => {
    const p = new SseParser();
    expect(p.feed('data: a\ndata: b\n\n')).toEqual([
      { event: 'message', data: 'a\nb' },
    ]);
  });

  it('emits nothing until the terminating blank line arrives', () => {
    const p = new SseParser();
    expect(p.feed('event: ready\nda')).toEqual([]);
    expect(p.feed('ta: x\n\n')).toEqual([{ event: 'ready', data: 'x' }]);
  });

  it('converts comment (keep-alive) lines to heartbeats', () => {
    const p = new SseParser();
    expect(p.feed(': keep-alive\n\nevent: ready\ndata: \n\n')).toEqual([
      { event: 'heartbeat', data: 'true' },
      { event: 'ready', data: '' },
    ]);
  });

  it('strips only one optional leading space after the colon', () => {
    const p = new SseParser();
    expect(p.feed('data:  two\n\n')).toEqual([
      { event: 'message', data: ' two' },
    ]);
  });

  it('tolerates CRLF line endings', () => {
    const p = new SseParser();
    expect(p.feed('event: ready\r\ndata: \r\n\r\n')).toEqual([
      { event: 'ready', data: '' },
    ]);
  });

  it('parses two events delivered in one chunk', () => {
    const p = new SseParser();
    expect(
      p.feed('event: ready\ndata: \n\nevent: finished\ndata: \n\n')
    ).toEqual([
      { event: 'ready', data: '' },
      { event: 'finished', data: '' },
    ]);
  });
});

describe('openSseAsWebSocket', () => {
  it('opens, maps events to WS payloads, then closes cleanly', async () => {
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      body: bodyOf([
        'event: ready\ndata: \n\n',
        'event: json_patch\ndata: [{"op":"add","path":"/x","value":1}]\n\n',
        'event: finished\ndata: \n\n',
      ]),
    } as Response);

    const socket = openSseAsWebSocket(
      '/api/x',
      fetchMock as unknown as typeof fetch
    );
    const messages: string[] = [];
    let opened = false;
    let closeEvt: { code?: number; wasClean?: boolean } | null = null;
    socket.onopen = () => {
      opened = true;
    };
    socket.onmessage = (e) => messages.push(e.data);
    socket.onclose = (e) => {
      closeEvt = e;
    };

    await vi.waitFor(() => expect(closeEvt).not.toBeNull());

    expect(opened).toBe(true);
    expect(messages).toEqual([
      '{"Ready":true}',
      '{"JsonPatch":[{"op":"add","path":"/x","value":1}]}',
      '{"finished":true}',
    ]);
    expect(closeEvt).toEqual({ code: 1000, wasClean: true });
    expect(fetchMock).toHaveBeenCalledWith(
      '/api/x',
      expect.objectContaining({ cache: 'no-store' })
    );
  });

  it.each([
    { events: [], messages: [] },
    { events: ['ready'], messages: ['{"Ready":true}', '{"finished":true}'] },
    {
      events: ['ready', 'finished'],
      messages: ['{"Ready":true}', '{"finished":true}'],
    },
  ])(
    'recognizes discovery completion at EOF for $events',
    async ({ events, messages }) => {
      const socket = openSseAsWebSocket(
        '/api/host/example/agents/discovered-options/sse?executor=CODEX',
        async () =>
          new Response(
            bodyOf(events.map((name) => `event: ${name}\ndata: \n\n`))
          )
      );
      const received: string[] = [];
      socket.onmessage = (event) => received.push(event.data);
      await new Promise<void>((resolve) => {
        socket.onclose = () => resolve();
      });
      expect(received).toEqual(messages);
    }
  );

  it.each([
    { path: '/api/scratch/DRAFT_WORKSPACE/example/stream/sse', chunks: [] },
    {
      path: '/api/scratch/DRAFT_WORKSPACE/example/stream/sse',
      chunks: ['event: ready\ndata: true\n\n'],
    },
    {
      path: '/api/host/example/workspaces/streams/sse?archived=true',
      chunks: ['event: ready\ndata: true\n\n'],
    },
    {
      path: '/api/approvals/stream/sse',
      chunks: ['event: ready\ndata: true\n\n'],
    },
  ])(
    'reports EOF without finished as a drop at $path',
    async ({ path, chunks }) => {
      const socket = openSseAsWebSocket(
        path,
        async () => new Response(bodyOf(chunks))
      );
      const closed = vi.fn();
      socket.onclose = closed;
      await vi.waitFor(() =>
        expect(closed).toHaveBeenCalledWith({ wasClean: false })
      );
    }
  );

  // Load-bearing for the backend's lagged-stream handling: the server drops
  // patches it cannot replay and aborts the body instead of ending it, relying
  // on the client to reconnect and pull a fresh snapshot. If a mid-stream abort
  // were reported as a clean close, `useJsonPatchWsStream` would not reconnect
  // (it skips reconnect only on code 1000 + wasClean) and the view would sit on
  // stale state forever.
  it('reports a mid-stream body abort as an unclean close', async () => {
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      body: abortingBodyOf([
        'event: ready\ndata: \n\n',
        'event: json_patch\ndata: [{"op":"add","path":"/x","value":1}]\n\n',
      ]),
    } as Response);

    const socket = openSseAsWebSocket(
      '/api/x',
      fetchMock as unknown as typeof fetch
    );
    const messages: string[] = [];
    let errored = false;
    let closeEvt: { code?: number; wasClean?: boolean } | null = null;
    socket.onmessage = (e) => messages.push(e.data);
    socket.onerror = () => {
      errored = true;
    };
    socket.onclose = (e) => {
      closeEvt = e;
    };

    await vi.waitFor(() => expect(closeEvt).not.toBeNull());

    // Everything delivered before the abort still counts.
    expect(messages).toEqual([
      '{"Ready":true}',
      '{"JsonPatch":[{"op":"add","path":"/x","value":1}]}',
    ]);
    expect(errored).toBe(true);
    expect(closeEvt).toEqual({ wasClean: false });
  });

  // WebKit drops an AbortSignal.any() signal once it is garbage-collected, so an
  // abort sent through one never reaches fetch and the response streams on
  // unread. Stand in for that with a combined signal that never aborts.
  it.each(['close', 'signal'])(
    'aborts the request on %s without a combined signal',
    async (via) => {
      const any = vi
        .spyOn(AbortSignal, 'any')
        .mockReturnValue(new AbortController().signal);
      const fetchMock = vi.fn(() => new Promise<Response>(() => {}));
      const outer = new AbortController();
      const socket = openSseAsWebSocket(
        '/api/x',
        fetchMock as unknown as typeof fetch,
        outer.signal
      );
      if (via === 'close') socket.close();
      else outer.abort();

      const [, init] = fetchMock.mock.calls[0] as unknown as [
        string,
        RequestInit,
      ];
      expect(init.signal?.aborted).toBe(true);
      any.mockRestore();
    }
  );

  it('cancels the response when a message handler throws', async () => {
    const cancel = vi.fn();
    const body = new ReadableStream<Uint8Array>({
      start: (c) => c.enqueue(new TextEncoder().encode('event: ready\n\n')),
      cancel,
    });
    const socket = openSseAsWebSocket('/api/x', (async () => ({
      ok: true,
      status: 200,
      body,
    })) as unknown as typeof fetch);
    socket.onmessage = () => {
      throw new Error('handler failed');
    };
    await vi.waitFor(() => expect(cancel).toHaveBeenCalled());
  });

  // streamJsonPatchEntries (used by useConversationHistory) subscribes through
  // addEventListener rather than the onX setters, so the adapter must deliver
  // events to that surface too — otherwise the conversation stream throws
  // "addEventListener is not a function" the moment SSE is enabled.
  it('delivers events to addEventListener subscribers', async () => {
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      status: 200,
      body: bodyOf([
        'event: ready\ndata: \n\n',
        'event: json_patch\ndata: [{"op":"add","path":"/x","value":1}]\n\n',
      ]),
    } as Response);

    const socket = openSseAsWebSocket(
      '/api/x',
      fetchMock as unknown as typeof fetch
    );
    const messages: string[] = [];
    let opened = false;
    let closed = false;
    socket.addEventListener('open', () => {
      opened = true;
    });
    socket.addEventListener('message', (e) =>
      messages.push((e as { data: string }).data)
    );
    socket.addEventListener('close', () => {
      closed = true;
    });

    await vi.waitFor(() => expect(closed).toBe(true));

    expect(opened).toBe(true);
    expect(messages).toEqual([
      '{"Ready":true}',
      '{"JsonPatch":[{"op":"add","path":"/x","value":1}]}',
    ]);
  });

  it('reports an error close when the response is not ok', async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValue({ ok: false, status: 500, body: null } as Response);
    const socket = openSseAsWebSocket(
      '/api/x',
      fetchMock as unknown as typeof fetch
    );
    let errored = false;
    let closeEvt: { code?: number; wasClean?: boolean } | null = null;
    socket.onerror = () => {
      errored = true;
    };
    socket.onclose = (e) => {
      closeEvt = e;
    };

    await vi.waitFor(() => expect(closeEvt).not.toBeNull());

    expect(errored).toBe(true);
    expect(closeEvt).toEqual({ code: 500, wasClean: false });
  });

  it('reports an error close when fetch rejects', async () => {
    const fetchMock = vi.fn().mockRejectedValue(new Error('network'));
    const socket = openSseAsWebSocket(
      '/api/x',
      fetchMock as unknown as typeof fetch
    );
    let closeEvt: { code?: number; wasClean?: boolean } | null = null;
    socket.onclose = (e) => {
      closeEvt = e;
    };

    await vi.waitFor(() => expect(closeEvt).not.toBeNull());

    expect(closeEvt).toEqual({ wasClean: false });
  });
});

describe('toSseUrl', () => {
  it('swaps a /ws suffix for /sse, preserving the query', () => {
    expect(toSseUrl('/api/workspaces/streams/ws?archived=false')).toBe(
      '/api/workspaces/streams/sse?archived=false'
    );
  });

  it('swaps a trailing /ws with no query', () => {
    expect(toSseUrl('/api/workspaces/123/git/diff/ws')).toBe(
      '/api/workspaces/123/git/diff/sse'
    );
  });

  it('handles host-scoped paths', () => {
    expect(toSseUrl('/api/host/H/workspaces/streams/ws')).toBe(
      '/api/host/H/workspaces/streams/sse'
    );
  });

  it('only rewrites the trailing /ws segment, not "ws" inside words', () => {
    expect(
      toSseUrl('/api/execution-processes/stream/session/ws?session_id=abc')
    ).toBe('/api/execution-processes/stream/session/sse?session_id=abc');
  });
});

describe('resolveStreamTransport', () => {
  it('uses SSE over https (HTTP/2 multiplexes past the 6-connection limit)', () => {
    expect(resolveStreamTransport({ protocol: 'https:', flag: null })).toBe(
      'sse'
    );
  });

  it('stays on WebSocket over plain http by default', () => {
    expect(resolveStreamTransport({ protocol: 'http:', flag: null })).toBe(
      'ws'
    );
  });

  it('opts into SSE over http via the flag (manual testing)', () => {
    expect(resolveStreamTransport({ protocol: 'http:', flag: 'sse' })).toBe(
      'sse'
    );
  });

  it('https takes precedence over a ws flag', () => {
    expect(resolveStreamTransport({ protocol: 'https:', flag: 'ws' })).toBe(
      'sse'
    );
  });
});
