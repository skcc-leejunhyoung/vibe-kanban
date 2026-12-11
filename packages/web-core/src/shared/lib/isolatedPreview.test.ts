import { runInNewContext } from 'node:vm';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ARTIFACT_CSP,
  forwardArtifactKey,
  isolatePreviewDocument,
  openArtifactLink,
  shouldForwardArtifactKey,
} from './isolatedPreview';

function preview(interactive = true, svg = false) {
  const nodes: {
    tag: string;
    textContent: string;
    attributes: Record<string, string>;
  }[] = [];
  const doc = {
    createElement: (tag: string) => {
      const attributes: Record<string, string> = {};
      return {
        tag,
        textContent: '',
        attributes,
        setAttribute: (name: string, value: string) =>
          (attributes[name] = value),
      };
    },
    head: {
      prepend: (node: (typeof nodes)[number]) => nodes.unshift(node),
      append: (node: (typeof nodes)[number]) => nodes.push(node),
    },
    documentElement: {
      get outerHTML() {
        return `<html><head>${nodes.map((node) => `<${node.tag}>${node.textContent}</${node.tag}>`).join('')}</head><body></body></html>`;
      },
    },
  };
  const html = isolatePreviewDocument(
    doc as unknown as Document,
    svg,
    interactive
      ? {
          channel: 'test-channel',
          initial: { status: 'input_required', message: '', editable: true },
        }
      : undefined
  );
  return {
    html,
    resize: nodes.find((node) =>
      node.textContent.includes('new ResizeObserver')
    )?.textContent,
    pinch: nodes.find((node) => node.textContent.includes('gesturestart'))
      ?.textContent,
    // SVG frames run only scripts carrying the policy nonce.
    pinchNonce: nodes.find((node) => node.textContent.includes('gesturestart'))
      ?.attributes.nonce,
    nonce: html.match(/'nonce-([^']+)'/)?.[1],
    guard: nodes.find((node) => node.textContent.includes("'click'"))!
      .textContent,
  };
}

describe('artifact pinch zoom', () => {
  it('zooms the document about the pointer, once per Safari pinch, only outside forms', () => {
    expect(preview(true).pinch).toBeUndefined();
    const svg = preview(false, true);
    expect(svg.pinchNonce).toBeDefined();
    expect(svg.pinchNonce).toBe(svg.nonce);
    const listeners: Record<string, (event: object) => void> = {};
    const style: Record<string, string> = {};
    const zoom = () => Number(style.zoom ?? 1);
    const root = {
      scrollLeft: 0,
      scrollTop: 0,
      get scrollWidth() {
        return 1000 * zoom();
      },
      get scrollHeight() {
        return 2000 * zoom();
      },
    };
    const shell = {};
    // A map under the pointer that zooms itself, when switched on.
    let mapZooms = false;
    class WheelEvent {
      defaultPrevented = false;
      constructor(
        public type: string,
        init: object
      ) {
        Object.assign(this, init);
      }
      preventDefault() {
        this.defaultPrevented = true;
      }
    }
    const context: Record<string, unknown> = {
      parent: shell,
      WheelEvent,
      innerWidth: 800,
      innerHeight: 600,
      addEventListener: (type: string, listener: (event: object) => void) =>
        (listeners[type] = listener),
      document: {
        scrollingElement: root,
        documentElement: {
          style: { setProperty: (k: string, v: string) => (style[k] = v) },
        },
        // The replayed event reaches the element under the pointer, then the
        // window listener.
        elementFromPoint: () => ({
          dispatchEvent: (event: WheelEvent) => {
            if (mapZooms) event.preventDefault();
            listeners.wheel(event);
          },
        }),
      },
    };
    runInNewContext(preview(false).pinch!, context);
    // An artifact's own top-level `const parent` must not break forwarding.
    context.parent = {};
    const fire = (type: string, init: object) => {
      const preventDefault = vi.fn();
      listeners[type]({
        type,
        preventDefault,
        defaultPrevented: false,
        ...init,
      });
      return preventDefault.mock.calls.length > 0;
    };
    const at = { clientX: 400, clientY: 300 };

    // Two-finger scrolling stays native.
    expect(fire('wheel', { ctrlKey: false, deltaY: 50, ...at })).toBe(false);
    expect(style.zoom).toBeUndefined();
    // A pinch zooms, and the point under the pointer stays put.
    expect(fire('wheel', { ctrlKey: true, deltaY: -50, ...at })).toBe(true);
    expect(zoom()).toBeCloseTo(Math.exp(0.5));
    expect((root.scrollLeft + 400) / root.scrollWidth).toBeCloseTo(0.4);
    // Safari sends ctrl+wheel alongside the gesture; only the gesture counts.
    const before = zoom();
    fire('gesturestart', { scale: 1 });
    fire('gesturechange', { scale: 2, ...at });
    fire('wheel', { ctrlKey: true, deltaY: -50, ...at });
    fire('gestureend', { scale: 2 });
    expect(zoom()).toBeCloseTo(before * 2);
    // A map or chart that zooms itself keeps the pinch.
    const own = zoom();
    expect(
      fire('wheel', {
        ctrlKey: true,
        deltaY: -50,
        defaultPrevented: true,
        ...at,
      })
    ).toBe(false);
    expect(zoom()).toBe(own);
    // A pinch Chrome handed to the app comes back from the shell only.
    fire('message', {
      source: {},
      data: { type: 'vibe:artifact:zoom', deltaY: 50, x: 400, y: 300 },
    });
    expect(zoom()).toBe(own);
    fire('message', {
      source: shell,
      data: { type: 'vibe:artifact:zoom', deltaY: 50, x: 400, y: 300 },
    });
    expect(zoom()).toBeCloseTo(own * Math.exp(-0.5));
    // ...unless the content under the pointer zooms itself.
    mapZooms = true;
    const mapped = zoom();
    fire('message', {
      source: shell,
      data: { type: 'vibe:artifact:zoom', deltaY: 50, x: 400, y: 300 },
    });
    expect(zoom()).toBe(mapped);
    mapZooms = false;
    // Safari: once content cancels the pinch's ctrl+wheel, the same pinch's
    // GestureEvents leave the document alone; the next pinch zooms again.
    const safari = zoom();
    fire('gesturestart', { scale: 1, ...at });
    fire('wheel', {
      ctrlKey: true,
      deltaY: -10,
      defaultPrevented: true,
      ...at,
    });
    expect(fire('gesturechange', { scale: 2, ...at })).toBe(true);
    fire('gestureend', { scale: 2, ...at });
    expect(zoom()).toBe(safari);
    fire('gesturestart', { scale: 1, ...at });
    fire('gesturechange', { scale: 0.5, ...at });
    fire('gestureend', { scale: 0.5, ...at });
    expect(zoom()).toBeCloseTo(Math.max(1, safari * 0.5));
    // A map's own ctrl+wheel outside a pinch (a mouse) does not claim the next
    // pinch; an iOS map that takes the two-finger touch does claim it.
    // Start from a known 1x: a pinch far out clamps there.
    fire('gesturestart', { scale: 1, ...at });
    fire('gesturechange', { scale: 0.01, ...at });
    fire('gestureend', { scale: 0.01, ...at });
    expect(zoom()).toBe(1);
    fire('wheel', {
      ctrlKey: true,
      deltaY: -10,
      defaultPrevented: true,
      ...at,
    });
    fire('gesturestart', { scale: 1, ...at });
    fire('gesturechange', { scale: 2, ...at });
    fire('gestureend', { scale: 2, ...at });
    expect(zoom()).toBeCloseTo(2);
    fire('gesturestart', { scale: 1, ...at });
    fire('touchmove', { touches: [{}, {}], defaultPrevented: true });
    fire('gesturechange', { scale: 2, ...at });
    fire('gestureend', { scale: 2, ...at });
    expect(zoom()).toBeCloseTo(2);
    // Clamped, and a gesture without a position zooms about the center.
    fire('gesturestart', { scale: 1 });
    fire('gesturechange', { scale: 100 });
    expect(zoom()).toBe(5);
    expect(Number.isFinite(root.scrollLeft + root.scrollTop)).toBe(true);
  });

  it('relays forwarded pinches from the app into the document frame only', () => {
    const relay = preview(false).html.match(
      /<script nonce="[^"]+">([\s\S]*?)<\/script>/
    )![1];
    let onMessage: (event: object) => void = () => {};
    const posted: unknown[] = [];
    const parent = {};
    runInNewContext(relay, {
      parent,
      addEventListener: (_: string, listener: (event: object) => void) =>
        (onMessage = listener),
      document: {
        documentElement: { style: {} },
        querySelector: () => ({
          contentWindow: { postMessage: (data: unknown) => posted.push(data) },
        }),
      },
    });
    const zoom = { type: 'vibe:artifact:zoom', deltaY: -10, x: 1, y: 2 };
    onMessage({ source: {}, data: zoom });
    onMessage({ source: parent, data: { ...zoom, x: 'evil' } });
    expect(posted).toEqual([]);
    onMessage({ source: parent, data: { ...zoom, extra: 'dropped' } });
    expect(posted).toEqual([zoom]);
  });
});

describe('interactive artifact layout', () => {
  it('keeps both sandboxes and the network policy while disabling document scrolling only for inputs', () => {
    const { html, resize } = preview();
    expect(html).toContain(ARTIFACT_CSP);
    expect(html).toContain('sandbox="allow-scripts"');
    expect(html).not.toContain('allow-same-origin');
    expect(html).not.toContain('scrolling="no"');
    expect(html).toContain('html,body{overflow:clip}');
    expect(html).toContain('height:auto!important');
    expect(resize).toBeDefined();
    for (const ordinary of [preview(false), preview(true, true)]) {
      expect(ordinary.resize).toBeUndefined();
      expect(ordinary.html).not.toContain('scrolling="no"');
      expect(ordinary.html).not.toContain('height:auto!important');
    }
  });

  it('measures growth, shrinkage and overflow without using the viewport-height floor or flooding updates', () => {
    const callbacks = new Map<string, () => void>();
    let measure: () => void;
    let frame: (() => void) | undefined;
    let height = 180;
    let overflow = 140;
    const setProperty = vi.fn();
    const root = {
      getBoundingClientRect: () => ({ height }),
      scrollHeight: 900,
      style: { setProperty },
    };
    const body = {
      getBoundingClientRect: () => ({ top: 20 }),
      get scrollHeight() {
        return overflow;
      },
    };
    const postMessage = vi.fn();
    let rootBackground = 'rgba(0, 0, 0, 0)';
    let bodyBackground = 'rgb(14, 22, 37)';
    runInNewContext(preview().resize!, {
      document: { documentElement: root, body },
      addEventListener: (name: string, callback: () => void) =>
        callbacks.set(name, callback),
      requestAnimationFrame: (callback: () => void) => {
        frame = callback;
      },
      getComputedStyle: (element: unknown) => ({
        marginBottom: '20px',
        backgroundColor: element === root ? rootBackground : bodyBackground,
      }),
      ResizeObserver: class {
        constructor(callback: () => void) {
          measure = callback;
        }
        observe() {}
      },
      MutationObserver: class {
        observe() {}
      },
      parent: { postMessage },
    });
    const flush = () => {
      const callback = frame;
      frame = undefined;
      callback?.();
    };
    callbacks.get('DOMContentLoaded')!();
    flush();
    expect(postMessage).toHaveBeenLastCalledWith(
      {
        type: 'vibe:artifact:resize',
        height: 180,
        background: 'rgb(14, 22, 37)',
      },
      '*'
    );
    rootBackground = 'rgb(255, 255, 255)';
    measure!();
    flush();
    expect(postMessage.mock.lastCall?.[0].background).toBe(
      'rgb(255, 255, 255)'
    );
    rootBackground = 'rgba(0, 0, 0, 0)';
    bodyBackground = 'rgba(0, 0, 0, 0)';
    measure!();
    flush();
    expect(postMessage.mock.lastCall?.[0].background).toBe('rgba(0, 0, 0, 0)');
    bodyBackground = 'rgb(14, 22, 37)';
    measure!();
    flush();
    expect(postMessage).toHaveBeenCalledTimes(4);
    postMessage.mockClear();
    height = 820;
    overflow = 780;
    measure!();
    measure!();
    flush();
    expect(postMessage).toHaveBeenCalledOnce();
    expect(postMessage.mock.lastCall?.[0].height).toBe(820);
    height = 100;
    overflow = 60;
    measure!();
    flush();
    expect(postMessage.mock.lastCall?.[0].height).toBe(100);
    overflow = 180;
    callbacks.get('load')!();
    flush();
    expect(postMessage.mock.lastCall?.[0].height).toBe(220);
    callbacks.get('resize')!();
    flush();
    expect(postMessage).toHaveBeenCalledTimes(3);
    height = 11200;
    overflow = 11160;
    measure!();
    flush();
    expect(setProperty).toHaveBeenLastCalledWith(
      'overflow-y',
      'auto',
      'important'
    );
    height = 180;
    overflow = 140;
    measure!();
    flush();
    expect(setProperty).toHaveBeenLastCalledWith(
      'overflow-y',
      'clip',
      'important'
    );
  });

  it('relays bounded resize messages from the inner frame only', () => {
    const html = preview().html;
    const relay = html.match(/<script nonce="[^"]+">([\s\S]*?)<\/script>/)![1];
    let listener: (event: unknown) => void;
    const inner = {};
    const postMessage = vi.fn();
    const style = { setProperty: vi.fn(), removeProperty: vi.fn() };
    runInNewContext(relay, {
      addEventListener: (_: string, callback: typeof listener) => {
        listener = callback;
      },
      document: {
        querySelector: () => ({ contentWindow: inner }),
        documentElement: { style },
      },
      parent: { postMessage },
    });
    for (const value of [NaN, Infinity, '100']) {
      listener!({
        source: inner,
        data: { type: 'vibe:artifact:resize', height: value },
      });
    }
    listener!({
      source: {},
      data: { type: 'vibe:artifact:resize', height: 900 },
    });
    expect(postMessage).not.toHaveBeenCalled();
    for (const [input, output] of [
      [-10, 0],
      [300, 300],
      [100000, 10000],
    ]) {
      listener!({
        source: inner,
        data: { type: 'vibe:artifact:resize', height: input },
      });
      expect(postMessage).toHaveBeenLastCalledWith(
        { type: 'vibe:artifact:resize', height: output },
        '*'
      );
    }
  });

  it('paints the wrapper with the opaque inner canvas so a short inner frame leaves no white edge', () => {
    const relay = preview().html.match(
      /<script nonce="[^"]+">([\s\S]*?)<\/script>/
    )![1];
    let listener: (event: unknown) => void;
    const inner = {};
    const postMessage = vi.fn();
    const style = { setProperty: vi.fn(), removeProperty: vi.fn() };
    runInNewContext(relay, {
      addEventListener: (_: string, callback: typeof listener) => {
        listener = callback;
      },
      document: {
        querySelector: () => ({ contentWindow: inner }),
        documentElement: { style },
      },
      parent: { postMessage },
    });
    const resize = (background: unknown) =>
      listener!({
        source: inner,
        data: { type: 'vibe:artifact:resize', height: 120, background },
      });
    resize('rgb(14, 22, 37)');
    expect(style.setProperty).toHaveBeenLastCalledWith(
      '--canvas',
      'rgb(14, 22, 37)'
    );
    expect(postMessage).toHaveBeenLastCalledWith(
      { type: 'vibe:artifact:resize', height: 120 },
      '*'
    );
    for (const background of [
      'rgba(0, 0, 0, 0)',
      'rgba(14, 22, 37, 0.5)',
      'red; color: blue',
      undefined,
    ]) {
      style.removeProperty.mockClear();
      resize(background);
      expect(style.removeProperty).toHaveBeenCalledExactlyOnceWith('--canvas');
    }
    expect(style.setProperty).toHaveBeenCalledOnce();
    expect(preview().html).toContain('background:var(--canvas,white)');
  });

  it('relays only bounded focus positions from the interactive inner frame', () => {
    const relay = preview().html.match(
      /<script nonce="[^"]+">([\s\S]*?)<\/script>/
    )![1];
    let listener: (event: unknown) => void;
    const inner = {};
    const postMessage = vi.fn();
    runInNewContext(relay, {
      addEventListener: (_: string, callback: typeof listener) => {
        listener = callback;
      },
      document: { querySelector: () => ({ contentWindow: inner }) },
      parent: { postMessage },
    });
    for (const [top, bottom] of [
      [-1, 20],
      [50, 20],
      [0, 10001],
      [NaN, 20],
      [0, Infinity],
    ]) {
      listener!({
        source: inner,
        data: { type: 'vibe:artifact:focus', top, bottom },
      });
    }
    const data = { type: 'vibe:artifact:focus', top: 400, bottom: 440 };
    listener!({ source: {}, data });
    expect(postMessage).not.toHaveBeenCalled();
    listener!({ source: inner, data });
    expect(postMessage).toHaveBeenCalledExactlyOnceWith(data, '*');
  });
});

// What the guard script reads from its document besides its listeners.
function guardGlobals() {
  class FakeKeyboardEvent {}
  for (const name of [
    'key',
    'code',
    'ctrlKey',
    'metaKey',
    'altKey',
    'shiftKey',
  ])
    Object.defineProperty(FakeKeyboardEvent.prototype, name, {
      configurable: true,
      get(this: Record<string, unknown>) {
        return this[`_${name}`];
      },
    });
  class FakeHTMLElement {}
  class FakeInput extends FakeHTMLElement {}
  const timers: (() => void)[] = [];
  return {
    document: { currentScript: { remove: vi.fn() } },
    window: {},
    setTimeout: (callback: () => void) => timers.push(callback),
    KeyboardEvent: FakeKeyboardEvent,
    HTMLElement: FakeHTMLElement,
    HTMLInputElement: FakeInput,
    timers,
  };
}

describe('artifact keys', () => {
  const base = {
    key: 'k',
    ctrlKey: false,
    metaKey: false,
    altKey: false,
    shiftKey: false,
    editable: false,
    composing: false,
    defaultPrevented: false,
  };

  it('passes shortcuts on but keeps typing, artifact-handled keys and keys that act on the artifact', () => {
    type Case = [Partial<typeof base>, boolean];
    const cases: Case[] = [
      [{}, true],
      [{ key: 'Escape' }, true],
      [{ key: '?' }, true],
      [{ key: 'k', editable: true }, false],
      [{ key: 'k', altKey: true, editable: true }, false],
      [{ key: 'Escape', editable: true }, true],
      [{ key: 'k', metaKey: true, editable: true }, true],
      [{ key: 'k', ctrlKey: true, editable: true }, true],
      [{ key: 'Tab', ctrlKey: true, editable: true }, true],
      [{ key: 'a', metaKey: true, shiftKey: true }, true],
      [{ key: 'A', metaKey: true, shiftKey: true, editable: true }, true],
      // Clipboard, undo and select-all act on the artifact, field or not.
      ...['a', 'c', 'v', 'x', 'z', 'Z', 'y'].flatMap((key): Case[] => [
        [{ key, metaKey: true, editable: true }, false],
        [{ key, ctrlKey: true }, false],
      ]),
      [{ key: 'z', metaKey: true, shiftKey: true }, false],
      [{ key: 'v', metaKey: true, shiftKey: true, editable: true }, false],
      // So does page zoom.
      ...['=', '+', '-', '0'].map(
        (key): Case => [{ key, metaKey: true }, false]
      ),
      // Enter and Space press a focused button even with a modifier.
      ...['Enter', ' '].flatMap((key): Case[] => [
        [{ key }, false],
        [{ key, metaKey: true }, false],
        [{ key, ctrlKey: true, editable: true }, false],
      ]),
      ...['Backspace', 'Delete', 'ArrowLeft', 'Home', 'PageDown'].map(
        (key): Case => [{ key, metaKey: true, editable: true }, false]
      ),
      ...['Tab', 'ArrowDown', 'ArrowLeft', 'PageDown', 'Home', 'End'].map(
        (key): Case => [{ key }, false]
      ),
      [{ key: 'Tab', ctrlKey: true }, true],
      [{ key: 'Meta', metaKey: true }, false],
      [{ key: 'Control', ctrlKey: true, editable: true }, false],
      [{ key: 'Shift', shiftKey: true }, false],
      [{ key: 'ArrowDown', altKey: true }, true],
      [{ key: '/', defaultPrevented: true }, false],
      [{ key: 'Escape', composing: true, editable: true }, false],
      [{ key: 'k', metaKey: true, composing: true, editable: true }, false],
    ];
    for (const [change, expected] of cases)
      expect([
        change,
        shouldForwardArtifactKey({ ...base, ...change }),
      ]).toEqual([change, expected]);
  });

  function keyFrame(svg = false) {
    const { guard, html } = preview(false, svg);
    const globals = guardGlobals();
    const post = vi.fn();
    let keydown: (event: unknown) => void = () => {};
    runInNewContext(guard, {
      ...globals,
      addEventListener: (type: string, callback: typeof keydown) => {
        if (type === 'keydown') keydown = callback;
      },
      parent: { postMessage: post },
    });
    const press = (
      key: string,
      options: {
        isTrusted?: boolean;
        target?: object;
        path?: object[];
        keyCode?: number;
        handle?: (event: { defaultPrevented: boolean }) => void;
      } = {}
    ) => {
      const event = Object.assign(
        Object.create(globals.KeyboardEvent.prototype),
        {
          _key: key,
          _code: `Key${key.toUpperCase()}`,
          _ctrlKey: false,
          _metaKey: key === 'k',
          _altKey: false,
          _shiftKey: false,
          repeat: false,
          isComposing: false,
          keyCode: options.keyCode ?? 0,
          defaultPrevented: false,
          isTrusted: options.isTrusted ?? true,
          target: options.target ?? {},
          composedPath: () => options.path ?? [options.target ?? {}],
        }
      );
      keydown(event);
      // The artifact's own handlers run after the guard's.
      options.handle?.(event);
      globals.timers.splice(0).forEach((run) => run());
    };
    return { press, post, globals, html };
  }

  it('reports untouched real keys with the private token, after the artifact had its turn', () => {
    for (const svg of [false, true]) {
      const { press, post, globals, html } = keyFrame(svg);
      expect(globals.document.currentScript.remove).toHaveBeenCalledOnce();
      press('g');
      const token = html.match(/e\.data\.token === "([^"]+)"/)?.[1];
      expect(token).toMatch(/^[0-9a-f-]{36}$/);
      expect(post).toHaveBeenCalledExactlyOnceWith(
        {
          type: 'vibe:artifact:key',
          token,
          key: 'g',
          code: 'KeyG',
          ctrlKey: false,
          metaKey: false,
          altKey: false,
          shiftKey: false,
          repeat: false,
        },
        '*'
      );
      post.mockClear();
      press('/', {
        handle: (event) => {
          event.defaultPrevented = true;
        },
      });
      press('g', { isTrusted: false });
      press('g', { target: new globals.HTMLInputElement() });
      // A field inside a web component, seen from here as its host element.
      press('g', { target: {}, path: [new globals.HTMLInputElement(), {}] });
      // Safari ends a composition before the keydown that commits it.
      press('Escape', { target: new globals.HTMLInputElement(), keyCode: 229 });
      expect(post).not.toHaveBeenCalled();
      press('Escape', { target: new globals.HTMLInputElement() });
      expect(post).toHaveBeenCalledOnce();
    }
  });

  it('reports the key the user pressed even if artifact code redefines the getters', () => {
    const { press, post, globals } = keyFrame();
    Object.defineProperty(globals.KeyboardEvent.prototype, 'key', {
      get: () => 'x',
    });
    press('g');
    expect(post).toHaveBeenCalledWith(
      expect.objectContaining({ key: 'g' }),
      '*'
    );
  });

  it('relays only token-bearing, bounded key reports from the inner frame', () => {
    for (const interactive of [false, true]) {
      const html = preview(interactive).html;
      const relay = html.match(
        /<script nonce="[^"]+">([\s\S]*?)<\/script>/
      )![1];
      const token = html.match(/e\.data\.token === "([^"]+)"/)![1];
      let listener: (event: unknown) => void;
      const inner = {};
      const postMessage = vi.fn();
      runInNewContext(relay, {
        addEventListener: (_: string, callback: typeof listener) => {
          listener = callback;
        },
        document: { querySelector: () => ({ contentWindow: inner }) },
        parent: { postMessage },
      });
      const report = {
        type: 'vibe:artifact:key',
        token,
        key: 'k',
        code: 'KeyK',
        metaKey: true,
      };
      for (const data of [
        { ...report, token: undefined },
        { ...report, token: 'forged' },
        { ...report, key: 'k'.repeat(33) },
        { ...report, code: 1 },
        'vibe:artifact:escape',
      ])
        listener!({ source: inner, data });
      listener!({ source: {}, data: report });
      expect(postMessage).not.toHaveBeenCalled();
      listener!({
        source: inner,
        data: { ...report, ctrlKey: 'yes', extra: 'dropped' },
      });
      expect(postMessage).toHaveBeenCalledExactlyOnceWith(
        {
          type: 'vibe:artifact:key',
          key: 'k',
          code: 'KeyK',
          ctrlKey: false,
          metaKey: true,
          altKey: false,
          shiftKey: false,
          repeat: false,
        },
        '*'
      );
    }
  });

  it('replays a key on the frame only for that frame', () => {
    class FakeKeyboardEvent {
      constructor(
        readonly type: string,
        init: object
      ) {
        Object.assign(this, init);
      }
    }
    vi.stubGlobal('KeyboardEvent', FakeKeyboardEvent);
    const contentWindow = {};
    const frame = {
      contentWindow,
      dispatchEvent: vi.fn(),
    } as unknown as HTMLIFrameElement;
    const data = { type: 'vibe:artifact:key', key: 'Escape', code: 'Escape' };
    const message = (source: object, value: unknown = data) =>
      ({ source, data: value }) as MessageEvent;
    expect(forwardArtifactKey(message({}), frame)).toBe(false);
    expect(forwardArtifactKey(message(contentWindow), null)).toBe(false);
    expect(
      forwardArtifactKey(
        message(contentWindow, { ...data, type: 'vibe:artifact:open' }),
        frame
      )
    ).toBe(false);
    expect(frame.dispatchEvent).not.toHaveBeenCalled();
    expect(forwardArtifactKey(message(contentWindow), frame)).toBe(true);
    // The real key-up stays in the artifact, so the app gets one right away.
    expect(
      vi.mocked(frame.dispatchEvent).mock.calls.map(([event]) => event)
    ).toEqual([
      expect.objectContaining({
        type: 'keydown',
        key: 'Escape',
        bubbles: true,
        cancelable: true,
      }),
      expect.objectContaining({ type: 'keyup', key: 'Escape', bubbles: true }),
    ]);
    vi.unstubAllGlobals();
  });
});

describe('artifact links', () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  function clickWith(svg = false) {
    let click: (event: unknown) => void = () => {};
    const postMessage = vi.fn();
    const location = { hash: '' };
    class FakeElement {}
    runInNewContext(preview(false, svg).guard, {
      ...guardGlobals(),
      addEventListener: (type: string, callback: typeof click) => {
        if (type === 'click') click = callback;
      },
      parent: { postMessage },
      location,
      Element: FakeElement,
      URL,
    });
    return (href: string | null, isTrusted = true, attribute = 'href') => {
      const link = Object.assign(new FakeElement(), {
        getAttribute: (name: string) => (name === attribute ? href : null),
      });
      const target = Object.assign(new FakeElement(), {
        closest: (selector: string) =>
          selector === 'a' && href !== null ? link : null,
      });
      const preventDefault = vi.fn();
      postMessage.mockClear();
      location.hash = '';
      click({ target, isTrusted, preventDefault });
      return {
        prevented: preventDefault.mock.calls.length > 0,
        postMessage,
        hash: location.hash,
      };
    };
  }

  it('reports a clicked https link instead of navigating the sandbox, regardless of target', () => {
    for (const svg of [false, true]) {
      const click = clickWith(svg);
      const { prevented, postMessage } = click(
        ' https://github.com/example/repo/pull/1 '
      );
      expect(prevented).toBe(true);
      expect(postMessage).toHaveBeenCalledExactlyOnceWith(
        {
          type: 'vibe:artifact:open',
          url: 'https://github.com/example/repo/pull/1',
        },
        '*'
      );
      expect(
        click('https://example.test/a', true, 'xlink:href').postMessage
      ).toHaveBeenCalledOnce();
    }
  });

  it('keeps the page in place without reporting scripted clicks or non-https links', () => {
    const click = clickWith();
    for (const href of [
      'http://example.test/',
      'data:text/html,<p>x</p>',
      'file:///etc/passwd',
      'pull/1',
      '//example.test/pull/1',
    ]) {
      const result = click(href);
      expect(result.prevented).toBe(true);
      expect(result.postMessage).not.toHaveBeenCalled();
    }
    const scripted = click('https://example.test/', false);
    expect(scripted.prevented).toBe(true);
    expect(scripted.postMessage).not.toHaveBeenCalled();
    // A srcdoc resolves fragments against the host URL, which would leave the
    // document; they stay a same-document jump.
    const fragment = click('#section');
    expect(fragment).toMatchObject({ prevented: true, hash: '#section' });
    expect(fragment.postMessage).not.toHaveBeenCalled();
    for (const href of ['JavaScript:void(0)', null, '']) {
      const result = click(href);
      expect(result).toMatchObject({ prevented: false, hash: '' });
      expect(result.postMessage).not.toHaveBeenCalled();
    }
  });

  it('relays only bounded https link reports from the inner frame', () => {
    for (const interactive of [false, true]) {
      const relay = preview(interactive).html.match(
        /<script nonce="[^"]+">([\s\S]*?)<\/script>/
      )![1];
      let listener: (event: unknown) => void;
      const inner = {};
      const postMessage = vi.fn();
      runInNewContext(relay, {
        addEventListener: (_: string, callback: typeof listener) => {
          listener = callback;
        },
        document: { querySelector: () => ({ contentWindow: inner }) },
        parent: { postMessage },
      });
      const send = (url: unknown, source: object = inner) =>
        listener!({
          source,
          data: { type: 'vibe:artifact:open', url, extra: 'dropped' },
        });
      for (const url of [
        'http://example.test/',
        'javascript:alert(1)',
        'data:text/html,x',
        42,
        `https://example.test/${'a'.repeat(8192)}`,
      ])
        send(url);
      send('https://example.test/', {});
      expect(postMessage).not.toHaveBeenCalled();
      send('https://example.test/pull/1');
      expect(postMessage).toHaveBeenCalledExactlyOnceWith(
        { type: 'vibe:artifact:open', url: 'https://example.test/pull/1' },
        '*'
      );
    }
  });

  it('opens an https link once per user activation', () => {
    const activation = { isActive: false };
    const opened = { opener: {} as unknown };
    const open = vi.fn(() => {
      activation.isActive = false;
      return opened;
    });
    vi.stubGlobal('navigator', { userActivation: activation });
    vi.stubGlobal('window', {
      location: { href: 'https://app.example.test/' },
      open,
    });
    const url = 'https://github.com/example/repo/pull/1';

    expect(openArtifactLink(url)).toBe(false);
    activation.isActive = true;
    for (const rejected of [
      'http://github.com/',
      'javascript:alert(1)',
      'data:text/html,x',
      'file:///etc/passwd',
      '/relative',
      undefined,
    ])
      expect(openArtifactLink(rejected)).toBe(false);
    expect(open).not.toHaveBeenCalled();

    expect(openArtifactLink(url)).toBe(true);
    expect(open).toHaveBeenCalledExactlyOnceWith(url, '_blank');
    expect(opened.opener).toBeNull();
    // Opening consumed the click, so a second report needs another click.
    expect(openArtifactLink(url)).toBe(false);
    activation.isActive = true;
    expect(openArtifactLink(url)).toBe(true);
    expect(open).toHaveBeenCalledTimes(2);
  });
});
