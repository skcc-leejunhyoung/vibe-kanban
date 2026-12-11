import { openExternalUrl } from '@vibe/ui/lib/open-url';
import {
  artifactInputBootstrap,
  type ArtifactInputBridge,
} from './artifactInputBridge';

// A second frame matters: its containing document's frame-src policy blocks
// self-navigation as well as nested frames. A single sandboxed srcdoc alone
// still lets arbitrary scripts navigate themselves to authenticated app URLs.
export const ARTIFACT_CSP =
  "default-src 'none'; script-src 'unsafe-inline' data:; style-src 'unsafe-inline' data:; img-src data:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";

export function dataUrl(mime: string, bytes: Uint8Array): string {
  let binary = '';
  for (let offset = 0; offset < bytes.length; offset += 8192) {
    binary += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
  }
  return `data:${mime};base64,${btoa(binary)}`;
}

// Serialized into the sandbox; keep this independent of the parent document.
function installArtifactAutoHeight() {
  addEventListener(
    'DOMContentLoaded',
    () => {
      const root = document.documentElement;
      const body = document.body;
      let previous = '';
      let scheduled = false;
      // The canvas takes the root's background, or the body's when the root
      // has none.
      const canvas = () => {
        const own = getComputedStyle(root).backgroundColor;
        return own === 'rgba(0, 0, 0, 0)' || own === 'transparent'
          ? getComputedStyle(body).backgroundColor
          : own;
      };
      const measure = () => {
        if (scheduled) return;
        scheduled = true;
        requestAnimationFrame(() => {
          scheduled = false;
          // scrollHeight on the root has a viewport-height floor and cannot shrink.
          const height = Math.ceil(
            Math.max(
              root.getBoundingClientRect().height,
              body.getBoundingClientRect().top +
                body.scrollHeight +
                (parseFloat(getComputedStyle(body).marginBottom) || 0)
            )
          );
          const background = canvas();
          if (`${height} ${background}` === previous) return;
          previous = `${height} ${background}`;
          // Oversized forms need a reachable fallback beyond the host height cap.
          root.style.setProperty(
            'overflow-y',
            height > 10000 ? 'auto' : 'clip',
            'important'
          );
          parent.postMessage(
            { type: 'vibe:artifact:resize', height, background },
            '*'
          );
        });
      };
      const observer = new ResizeObserver(measure);
      observer.observe(root);
      observer.observe(body);
      new MutationObserver(measure).observe(body, {
        subtree: true,
        childList: true,
        characterData: true,
        attributes: true,
      });
      addEventListener('resize', measure);
      addEventListener('load', measure, true);
      addEventListener('focusin', (event) => {
        if (!event.isTrusted || !(event.target instanceof Element)) return;
        const { top, bottom } = event.target.getBoundingClientRect();
        parent.postMessage({ type: 'vibe:artifact:focus', top, bottom }, '*');
      });
      measure();
    },
    { once: true }
  );
}

// Serialized into the sandbox. Pinch zooms the artifact document itself (CSS
// zoom, like the browser's own zoom) about the pointer; two-finger scrolling
// stays native. A pinch inside this frame never reaches the app, so without
// this it zooms the whole app. Safari 18+ sends ctrl+wheel alongside its
// GestureEvents, so a gesture owns the zoom while it lasts. Chrome may hand a
// pinch over this out-of-process frame to the app instead, which forwards it
// as a `vibe:artifact:zoom` message, replayed here as a wheel event. Content
// that zooms itself (maps, charts) cancels the event first and keeps it.
// ponytail: one reflow per step, so a ~5k-row table pinches at ~10fps;
// preview with a transform and commit on gesture end if that matters.
function installArtifactPinchZoom() {
  // Captured now: an artifact's own top-level `const parent` would shadow it.
  const shell = parent;
  let zoom = 1;
  let gesture = 0;
  // Set when content cancels a pinch's ctrl+wheel (Safari trackpad) or
  // two-finger touchmove (iOS), so its GestureEvents leave the document alone
  // too; each gesture starts unclaimed.
  let contentOwns = false;
  const pinch = (deltaY: number, x: number, y: number) => {
    const next = Math.min(
      5,
      Math.max(1, zoom * Math.exp(-Math.max(-50, Math.min(50, deltaY)) * 0.01))
    );
    zoomTo(next, x, y);
  };
  const zoomTo = (next: number, x: number, y: number) => {
    if (!Number.isFinite(next) || next === zoom) return;
    const root = document.scrollingElement ?? document.documentElement;
    if (!Number.isFinite(x) || !Number.isFinite(y)) {
      x = innerWidth / 2;
      y = innerHeight / 2;
    }
    const fx = (root.scrollLeft + x) / root.scrollWidth;
    const fy = (root.scrollTop + y) / root.scrollHeight;
    zoom = next;
    document.documentElement.style.setProperty('zoom', String(zoom));
    root.scrollLeft = fx * root.scrollWidth - x;
    root.scrollTop = fy * root.scrollHeight - y;
  };
  addEventListener(
    'wheel',
    (event) => {
      if (!event.ctrlKey) return;
      if (event.defaultPrevented) {
        contentOwns = true;
        return;
      }
      event.preventDefault();
      if (!gesture) pinch(event.deltaY, event.clientX, event.clientY);
    },
    { passive: false }
  );
  // Replay a forwarded pinch where it happened, so content that zooms itself
  // gets it first and the listener above zooms the document otherwise.
  addEventListener('message', (event) => {
    const data = event.data;
    if (event.source !== shell || data?.type !== 'vibe:artifact:zoom') return;
    (
      document.elementFromPoint(data.x, data.y) ?? document.documentElement
    ).dispatchEvent(
      new WheelEvent('wheel', {
        bubbles: true,
        cancelable: true,
        ctrlKey: true,
        deltaY: data.deltaY,
        clientX: data.x,
        clientY: data.y,
      })
    );
  });
  const onGesture = (event: Event) => {
    if (event.defaultPrevented) return;
    event.preventDefault();
    const { scale, clientX, clientY } = event as Event & {
      scale: number;
      clientX: number;
      clientY: number;
    };
    if (event.type === 'gesturestart') {
      gesture = 1;
      contentOwns = false;
    } else if (event.type === 'gestureend') gesture = 0;
    else if (gesture && scale > 0) {
      if (!contentOwns)
        zoomTo(
          Math.min(5, Math.max(1, (zoom * scale) / gesture)),
          clientX,
          clientY
        );
      gesture = scale;
    }
  };
  addEventListener(
    'touchmove',
    (event) => {
      if (event.touches.length > 1 && event.defaultPrevented)
        contentOwns = true;
    },
    { passive: true }
  );
  addEventListener('gesturestart', onGesture);
  addEventListener('gesturechange', onGesture);
  addEventListener('gestureend', onGesture);
}

/**
 * Whether a key pressed in an artifact goes on to the app's shortcuts. A bare
 * modifier is no shortcut. The browser has already acted on the key inside
 * the artifact, so keys with an effect there stay: Enter and Space (they
 * press a focused button even with Cmd or Ctrl), the clipboard, undo and
 * select-all commands, page zoom, and, without a Cmd/Ctrl/Alt chord, focus
 * and scroll keys. In a field only Escape and Cmd/Ctrl shortcuts go, minus
 * the caret and deletion ones, so Cmd+Enter in a field never sends the chat,
 * as in the app's own fields. A key the artifact handled or an IME
 * composition never goes. Serialized into the sandbox; keep it
 * self-contained.
 */
export function shouldForwardArtifactKey(key: {
  key: string;
  ctrlKey: boolean;
  metaKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
  editable: boolean;
  composing: boolean;
  defaultPrevented: boolean;
}): boolean {
  if (
    key.defaultPrevented ||
    key.composing ||
    /^(Enter| |Shift|Control|Alt|AltGraph|Meta|CapsLock)$/.test(key.key)
  )
    return false;
  const command = key.ctrlKey || key.metaKey;
  if (
    command &&
    (/^[=+\-0]$/.test(key.key) ||
      (key.shiftKey ? /^[vz]$/i : /^[acvxyz]$/i).test(key.key))
  )
    return false;
  if (key.editable)
    return (
      key.key === 'Escape' ||
      (command &&
        !/^(Backspace|Delete|Arrow\w+|Home|End|PageUp|PageDown)$/.test(key.key))
    );
  return (
    command ||
    key.altKey ||
    !/^(Tab|Arrow\w+|PageUp|PageDown|Home|End)$/.test(key.key)
  );
}

// Serialized into the sandbox. A key pressed in the artifact ends in its own
// document, so app shortcuts never see it; this reports the ones the artifact
// leaves alone, after its own handlers ran. The token leaves the DOM with this
// script and the wrapper drops reports without it, so artifact code cannot
// post keys of its own, and the key getters are captured before artifact code
// could redefine them to rewrite a real key press.
function installArtifactKeyForward(
  token: string,
  shouldForward: typeof shouldForwardArtifactKey
) {
  document.currentScript?.remove();
  const shell = parent;
  const post = shell.postMessage.bind(shell);
  const later = setTimeout.bind(window);
  const read = (name: string) =>
    Function.prototype.call.bind(
      Object.getOwnPropertyDescriptor(KeyboardEvent.prototype, name)!.get!
    );
  const key = read('key');
  const code = read('code');
  const ctrlKey = read('ctrlKey');
  const metaKey = read('metaKey');
  const altKey = read('altKey');
  const shiftKey = read('shiftKey');
  addEventListener('keydown', (event) => {
    if (!event.isTrusted) return;
    const report = {
      type: 'vibe:artifact:key',
      token,
      key: key(event),
      code: code(event),
      ctrlKey: ctrlKey(event),
      metaKey: metaKey(event),
      altKey: altKey(event),
      shiftKey: shiftKey(event),
      repeat: event.repeat,
    };
    // A field inside a web component reports its host as the target here.
    const target = event.composedPath()[0];
    const editable =
      target instanceof HTMLElement &&
      (target.isContentEditable ||
        /^(TEXTAREA|SELECT)$/.test(target.tagName) ||
        (target instanceof HTMLInputElement &&
          !/^(button|checkbox|color|file|image|radio|range|reset|submit)$/.test(
            target.type
          )));
    // Safari ends a composition before the keydown that commits it.
    const composing = event.isComposing || event.keyCode === 229;
    later(() => {
      if (
        shouldForward({
          ...report,
          editable,
          composing,
          defaultPrevented: event.defaultPrevented,
        })
      )
        post(report, '*');
    }, 0);
  });
}

/**
 * Replays a key the artifact reported on its frame, so app shortcuts see it
 * as they would with the frame itself focused. The real key-up stays in the
 * artifact, so a key-up follows at once: react-hotkeys-hook counts a key as
 * held until it sees one, and a held `w` would turn a later bare Control into
 * mod+w.
 */
export function forwardArtifactKey(
  event: MessageEvent,
  frame: HTMLIFrameElement | null
): boolean {
  const data = event.data;
  if (
    !frame ||
    event.source !== frame.contentWindow ||
    data?.type !== 'vibe:artifact:key' ||
    typeof data.key !== 'string' ||
    typeof data.code !== 'string'
  )
    return false;
  for (const type of ['keydown', 'keyup'])
    frame.dispatchEvent(
      new KeyboardEvent(type, {
        key: data.key,
        code: data.code,
        ctrlKey: data.ctrlKey === true,
        metaKey: data.metaKey === true,
        altKey: data.altKey === true,
        shiftKey: data.shiftKey === true,
        repeat: data.repeat === true,
        bubbles: true,
        cancelable: true,
      })
    );
  return true;
}

/**
 * Opens a link the user clicked inside an isolated preview. The sandbox may
 * not open popups or navigate the app; its script reports the click instead.
 * A click in the sandbox activates this window too, and opening a window
 * consumes that activation, so a script cannot open links on its own or
 * several per click.
 */
export function openArtifactLink(url: unknown): boolean {
  if (typeof url !== 'string' || !navigator.userActivation?.isActive)
    return false;
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return false;
  }
  return parsed.protocol === 'https:' && openExternalUrl(parsed.href);
}

export function isolatePreviewDocument(
  doc: Document,
  svg = false,
  input?: ArtifactInputBridge
): string {
  const escape = (text: string) =>
    text
      .replaceAll('&', '&amp;')
      .replaceAll('"', '&quot;')
      .replaceAll('<', '&lt;');
  const nonce = crypto.randomUUID().replaceAll('-', '');
  const keyToken = crypto.randomUUID();
  const guard = doc.createElement('script');
  guard.setAttribute('nonce', nonce);
  guard.textContent = `(${installArtifactKeyForward.toString()})(${JSON.stringify(keyToken)}, ${shouldForwardArtifactKey.toString()});
addEventListener('error', e => parent.postMessage({ type: 'vibe:artifact:error', message: String(e.message || 'Resource failed to load').slice(0, 500) }, '*'), true);
addEventListener('unhandledrejection', () => parent.postMessage({ type: 'vibe:artifact:error', message: 'An asynchronous script or dependency failed. Use Source or development server Preview.' }, '*'));
addEventListener('click', e => { const link = e.target instanceof Element ? e.target.closest('a') : null; const href = (link?.getAttribute('href') ?? link?.getAttribute('xlink:href') ?? '').trim(); if (!href || /^javascript:/i.test(href)) return; e.preventDefault(); if (href.startsWith('#')) { location.hash = href; return; } let url; try { url = new URL(href); } catch { return; } if (e.isTrusted && url.protocol === 'https:') parent.postMessage({ type: 'vibe:artifact:open', url: url.href }, '*'); }, true);`;
  doc.head.prepend(guard);
  // Inline forms size themselves to their content and clip overflow, so only
  // previews that scroll get pinch zoom.
  if (!input) {
    const pinch = doc.createElement('script');
    pinch.setAttribute('nonce', nonce);
    pinch.textContent = `(${installArtifactPinchZoom.toString()})();`;
    doc.head.prepend(pinch);
  }
  if (input && !svg) {
    const layout = doc.createElement('style');
    layout.textContent =
      'html,body{height:auto!important;min-height:0!important;max-height:none!important}html{overflow:clip!important}body{overflow:visible!important}';
    doc.head.append(layout);
    const resize = doc.createElement('script');
    resize.textContent = `(${installArtifactAutoHeight.toString()})();`;
    doc.head.prepend(resize);
    const bootstrap = doc.createElement('script');
    bootstrap.textContent = artifactInputBootstrap(input);
    doc.head.prepend(bootstrap);
  }
  const policy = svg
    ? ARTIFACT_CSP.replace(
        "script-src 'unsafe-inline' data:",
        `script-src 'nonce-${nonce}'`
      )
    : ARTIFACT_CSP;
  const inner = `<!doctype html>${doc.documentElement.outerHTML}`;
  const bridge =
    input && !svg
      ? `const channel = ${JSON.stringify(input.channel)}; if (e.source === parent && e.data?.type === 'vibe:artifact:state' && e.data.channel === channel) { document.querySelector('iframe')?.contentWindow.postMessage({ type: e.data.type, value: e.data.value, draft: e.data.draft }, '*'); return; } if (e.source === document.querySelector('iframe')?.contentWindow) { if (e.data?.type === 'vibe:artifact:input' && e.data.channel === channel && ['ready', 'draft', 'submit', 'cancel', 'request'].includes(e.data.event)) { parent.postMessage(e.data, '*'); return; } if (e.data?.type === 'vibe:artifact:focus' && Number.isFinite(e.data.top) && Number.isFinite(e.data.bottom) && e.data.top >= 0 && e.data.bottom >= e.data.top && e.data.bottom <= 10000) { parent.postMessage({ type: e.data.type, top: e.data.top, bottom: e.data.bottom }, '*'); return; } }`
      : '';
  // The white default page is painted here, never on the host iframe. At a
  // fractional position WebKit clips the inner frame a pixel short of this
  // wrapper, so the wrapper takes the inner canvas color whenever it is
  // opaque; otherwise that pixel shows as a hairline along the edge.
  return `<!doctype html><meta http-equiv="Content-Security-Policy" content="${escape(policy)}"><style>html,body,iframe{border:0;margin:0;width:100%;height:100%;display:block;background:var(--canvas,white)}${input && !svg ? 'html,body{overflow:clip}' : ''}</style><script nonce="${nonce}">addEventListener('message', e => { if (e.source === parent && e.data?.type === 'vibe:artifact:zoom') { const d = e.data; if ([d.deltaY, d.x, d.y].every(Number.isFinite)) document.querySelector('iframe')?.contentWindow.postMessage({ type: d.type, deltaY: d.deltaY, x: d.x, y: d.y }, '*'); return; } ${bridge} if (e.source !== document.querySelector('iframe')?.contentWindow) return; if (e.data?.type === 'vibe:artifact:key' && e.data.token === ${JSON.stringify(keyToken)} && typeof e.data.key === 'string' && e.data.key.length <= 32 && typeof e.data.code === 'string' && e.data.code.length <= 32) parent.postMessage({ type: e.data.type, key: e.data.key, code: e.data.code, ctrlKey: e.data.ctrlKey === true, metaKey: e.data.metaKey === true, altKey: e.data.altKey === true, shiftKey: e.data.shiftKey === true, repeat: e.data.repeat === true }, '*'); else if (e.data?.type === 'vibe:artifact:error' && typeof e.data.message === 'string') parent.postMessage({ type: e.data.type, message: e.data.message.slice(0, 500) }, '*'); else if (e.data?.type === 'vibe:artifact:open' && typeof e.data.url === 'string' && e.data.url.length <= 8192 && e.data.url.startsWith('https://')) parent.postMessage({ type: e.data.type, url: e.data.url }, '*'); else if (e.data?.type === 'vibe:artifact:resize' && Number.isFinite(e.data.height)) { if (/^rgb\\(\\d{1,3}, \\d{1,3}, \\d{1,3}\\)$/.test(e.data.background)) document.documentElement.style.setProperty('--canvas', e.data.background); else document.documentElement.style.removeProperty('--canvas'); parent.postMessage({ type: e.data.type, height: Math.max(0, Math.min(10000, e.data.height)) }, '*'); } });</script><iframe title="Artifact document" sandbox="allow-scripts" referrerpolicy="no-referrer" srcdoc="${escape(inner)}"></iframe>`;
}
