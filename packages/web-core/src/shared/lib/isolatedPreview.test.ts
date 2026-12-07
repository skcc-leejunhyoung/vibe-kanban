import { runInNewContext } from 'node:vm';
import { describe, expect, it, vi } from 'vitest';
import { ARTIFACT_CSP, isolatePreviewDocument } from './isolatedPreview';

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
