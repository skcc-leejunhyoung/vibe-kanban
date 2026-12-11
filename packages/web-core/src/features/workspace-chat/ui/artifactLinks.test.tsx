import {
  act,
  createElement,
  isValidElement,
  type ReactElement,
  type ReactNode,
  type RefObject,
} from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { renderToStaticMarkup } from 'react-dom/server';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ArtifactInteraction, ArtifactReference } from 'shared/types';
import { ArtifactViewer } from './ArtifactCards';
import { ArtifactInputFrame } from './ArtifactInputFrame';
import { DrawerArtifact } from './DrawerArtifact';

// Every place that shows an isolated HTML artifact to a user must route a
// reported link click through the shared handler and keep its own messages.

const state = vi.hoisted(() => {
  vi.stubGlobal('window', new EventTarget());
  return { queries: {} as Record<string, unknown>, channel: '' };
});
vi.mock('@tanstack/react-query', async (original) => ({
  ...(await original<typeof import('@tanstack/react-query')>()),
  useQuery: ({ queryKey }: { queryKey: string[] }) =>
    state.queries[queryKey[0]],
  useQueryClient: () => ({ cancelQueries: vi.fn() }),
}));
vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));
vi.mock('@/shared/hooks/auth/useAuth', () => ({
  useAuth: () => ({
    isLoaded: true,
    isSignedIn: true,
    userId: 'synthetic-account',
  }),
}));
vi.mock('@/shared/lib/api', () => ({
  artifactsApi: {},
  drawerArtifactsApi: {},
  ownedArtifactsApi: {},
}));
vi.mock('./useArtifactAutomation', () => ({
  useArtifactAutomation: () => ({}),
}));
vi.mock('./artifact-preview', async (original) => ({
  ...(await original<typeof import('./artifact-preview')>()),
  buildArtifactPreview: (...args: unknown[]) => {
    state.channel = (args[4] as { channel: string }).channel;
    return { srcDoc: '<p>Synthetic</p>', warnings: [] };
  },
}));

const srcDoc = '<p>Synthetic</p>';
const artifact: ArtifactReference = {
  id: 'synthetic-artifact',
  execution_id: 'synthetic-execution',
  name: 'board.html',
  path: 'board.html',
  mime: 'text/html',
  content_hash: 'a'.repeat(64),
  source_entry: 1,
  source: 'tool_or_message',
  url: null,
  size_bytes: 100,
  status: 'ready',
  error: null,
};
const interaction: ArtifactInteraction = {
  reference: {
    request_id: 'synthetic-request',
    session_id: 'synthetic-session',
    execution_id: 'synthetic-execution',
  },
  workspace_id: 'synthetic-workspace',
  owner_host: 'synthetic-host',
  owner_id: 'synthetic-owner',
  artifact_id: 'synthetic-artifact',
  artifact_hash: 'synthetic-hash',
  version: 'synthetic-version',
  schema: { type: 'object', properties: {} },
  delivery: 'follow_up',
  handler: null,
  state: 'input_required',
  created_at: '2030-01-01T00:00:00Z',
  expires_at: '2030-01-01T10:00:00Z',
  result_process_id: null,
  error: null,
  automation: null,
};
state.queries = {
  'artifact-content': {
    data: { blob: new Blob([]), text: '', preview: { srcDoc, warnings: [] } },
    isPending: false,
    error: null,
  },
  'drawer-artifact-document': {
    data: {
      id: 'synthetic-artifact',
      note_id: 'synthetic-note',
      name: 'Synthetic board',
      path: 'index.html',
      version: 'synthetic-version',
      files: [{ path: 'index.html', mime: 'text/html', bytes: [] }],
    },
    error: null,
    isError: false,
  },
  'drawer-artifact-data': {
    data: { data: {}, revision: 1, updated_at: null, request: null },
    error: null,
    isError: false,
  },
};

const locations: [string, () => ReactNode][] = [
  [
    'chat artifact viewer (also opened from Drawer note tiles)',
    () =>
      ArtifactViewer({
        artifact,
        scope: {
          processId: 'synthetic-execution',
          workspaceId: 'synthetic-workspace',
          sessionId: 'synthetic-session',
          hostId: null,
        },
      }),
  ],
  [
    'input and automation artifact',
    () =>
      ArtifactInputFrame({
        srcDoc,
        channel: 'synthetic-channel',
        interaction,
        hostId: null,
        title: 'board.html',
        refresh: async () => {},
        updated: () => {},
        disconnected: false,
      }),
  ],
  [
    'independent Drawer dashboard',
    () =>
      DrawerArtifact({
        id: 'synthetic-artifact',
        noteId: 'synthetic-note',
        hostId: null,
        archived: false,
      }),
  ],
];

let root: Root;
let view: ReactNode;
let render: () => ReactNode;
const activation = { isActive: true };
// Like browsers, opening a window consumes the click's activation.
const open = vi.fn(() => {
  activation.isActive = false;
  return { opener: {} };
});
const inner = { postMessage: vi.fn() };
const dispatchEvent = vi.fn();

function Probe() {
  view = render();
  return null;
}

function findFrame(node: ReactNode): ReactElement | undefined {
  if (Array.isArray(node)) {
    for (const child of node) {
      const found = findFrame(child);
      if (found) return found;
    }
    return undefined;
  }
  if (!isValidElement(node)) return undefined;
  if (node.type === 'iframe') return node;
  return findFrame((node.props as { children?: ReactNode }).children);
}

async function post(data: unknown, source: object = inner) {
  await act(async () => {
    window.dispatchEvent(Object.assign(new Event('message'), { source, data }));
  });
}

beforeEach(() => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const dom = Object.assign(new EventTarget(), {
    nodeType: 9,
    activeElement: null,
  });
  vi.stubGlobal('document', dom);
  vi.stubGlobal(
    'window',
    Object.assign(new EventTarget(), {
      document: dom,
      HTMLIFrameElement: class {},
      location: { href: 'https://app.example.test/' },
      open,
    })
  );
  vi.stubGlobal('navigator', { userActivation: activation });
  activation.isActive = true;
  state.channel = 'synthetic-channel';
  open.mockClear();
  inner.postMessage.mockClear();
  dispatchEvent.mockClear();
  vi.stubGlobal(
    'KeyboardEvent',
    class {
      constructor(
        readonly type: string,
        init: object
      ) {
        Object.assign(this, init);
      }
    }
  );
  root = createRoot(
    Object.assign(new EventTarget(), {
      nodeType: 1,
      tagName: 'DIV',
      ownerDocument: dom,
    }) as unknown as HTMLElement
  );
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

async function show(location: () => ReactNode) {
  render = location;
  await act(async () => root.render(createElement(Probe)));
  const frame = findFrame(view);
  expect(frame?.props).toMatchObject({ sandbox: 'allow-scripts', srcDoc });
  (frame as unknown as { ref: RefObject<unknown> }).ref.current = {
    contentWindow: inner,
    clientHeight: 1000,
    dispatchEvent,
  };
}

describe.each(locations)('%s', (_, location) => {
  it('opens a clicked https link in the browser and keeps the artifact', async () => {
    await show(location);
    await post({
      type: 'vibe:artifact:open',
      url: 'https://github.com/example/repo/pull/1',
    });
    expect(open).toHaveBeenCalledExactlyOnceWith(
      'https://github.com/example/repo/pull/1',
      '_blank'
    );
    expect(findFrame(view)?.props.srcDoc).toBe(srcDoc);
  });

  it('ignores link reports without a click, from other frames, or for non-https URLs', async () => {
    await show(location);
    activation.isActive = false;
    await post({ type: 'vibe:artifact:open', url: 'https://example.test/' });
    activation.isActive = true;
    await post(
      { type: 'vibe:artifact:open', url: 'https://example.test/' },
      { postMessage: vi.fn() }
    );
    for (const url of [
      'http://example.test/',
      'javascript:alert(1)',
      'data:text/html,x',
      'file:///etc/passwd',
    ])
      await post({ type: 'vibe:artifact:open', url });
    expect(open).not.toHaveBeenCalled();
    // One click reports one link; a second report in the same burst is dropped.
    await post({ type: 'vibe:artifact:open', url: 'https://example.test/1' });
    await post({ type: 'vibe:artifact:open', url: 'https://example.test/2' });
    expect(open).toHaveBeenCalledOnce();
  });

  it('keeps its error and existing frame messages', async () => {
    await show(location);
    await post({ type: 'vibe:artifact:error', message: 'Synthetic failure' });
    expect(renderToStaticMarkup(view as ReactElement)).toContain(
      'Synthetic failure'
    );
    await post({ type: 'vibe:artifact:resize', height: 321 });
    await post({
      type: 'vibe:artifact:input',
      channel: state.channel,
      event: 'ready',
    });
    const height = (
      findFrame(view)?.props as { style?: { height?: number } } | undefined
    )?.style?.height;
    if (location !== locations[0][1]) {
      expect(height).toBe(321);
      expect(inner.postMessage).toHaveBeenCalledWith(
        expect.objectContaining({ type: 'vibe:artifact:state' }),
        '*'
      );
    }
    expect(open).not.toHaveBeenCalled();
  });

  it('replays a key reported by its own frame for the app shortcuts', async () => {
    await show(location);
    const key = { type: 'vibe:artifact:key', key: 'k', code: 'KeyK' };
    await post({ ...key, metaKey: true }, { postMessage: vi.fn() });
    await post({ ...key, key: 1 });
    expect(dispatchEvent).not.toHaveBeenCalled();
    await post({ ...key, metaKey: true, shiftKey: 'yes' });
    const init = {
      key: 'k',
      code: 'KeyK',
      ctrlKey: false,
      metaKey: true,
      altKey: false,
      shiftKey: false,
      repeat: false,
      bubbles: true,
      cancelable: true,
    };
    // A key-up follows so the app does not keep the key held.
    expect(dispatchEvent.mock.calls).toEqual([
      [{ type: 'keydown', ...init }],
      [{ type: 'keyup', ...init }],
    ]);
  });
});
