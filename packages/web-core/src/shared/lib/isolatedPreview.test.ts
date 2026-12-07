import { runInNewContext } from 'node:vm';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  ARTIFACT_CSP,
  isolatePreviewDocument,
  openArtifactLink,
} from './isolatedPreview';

function preview(interactive = true, svg = false) {
  const nodes: { tag: string; textContent: string }[] = [];
  const doc = {
    createElement: (tag: string) => ({
      tag,
      textContent: '',
      setAttribute() {},
    }),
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
    guard: nodes.find((node) => node.textContent.includes("'keydown'"))!
      .textContent,
  };
}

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
