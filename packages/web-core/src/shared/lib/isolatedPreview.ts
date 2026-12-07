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
  const escapeKey = doc.createElement('script');
  escapeKey.setAttribute('nonce', nonce);
  escapeKey.textContent = `addEventListener('keydown', e => { if (e.key === 'Escape') parent.postMessage('vibe:artifact:escape', '*'); }, true);
addEventListener('error', e => parent.postMessage({ type: 'vibe:artifact:error', message: String(e.message || 'Resource failed to load').slice(0, 500) }, '*'), true);
addEventListener('unhandledrejection', () => parent.postMessage({ type: 'vibe:artifact:error', message: 'An asynchronous script or dependency failed. Use Source or development server Preview.' }, '*'));
addEventListener('click', e => { const link = e.target instanceof Element ? e.target.closest('a') : null; const href = (link?.getAttribute('href') ?? link?.getAttribute('xlink:href') ?? '').trim(); if (!href || /^javascript:/i.test(href)) return; e.preventDefault(); if (href.startsWith('#')) { location.hash = href; return; } let url; try { url = new URL(href); } catch { return; } if (e.isTrusted && url.protocol === 'https:') parent.postMessage({ type: 'vibe:artifact:open', url: url.href }, '*'); }, true);`;
  doc.head.prepend(escapeKey);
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
  return `<!doctype html><meta http-equiv="Content-Security-Policy" content="${escape(policy)}"><style>html,body,iframe{border:0;margin:0;width:100%;height:100%;display:block;background:var(--canvas,white)}${input && !svg ? 'html,body{overflow:clip}' : ''}</style><script nonce="${nonce}">addEventListener('message', e => { ${bridge} if (e.source !== document.querySelector('iframe')?.contentWindow) return; if (e.data === 'vibe:artifact:escape') parent.postMessage(e.data, '*'); else if (e.data?.type === 'vibe:artifact:error' && typeof e.data.message === 'string') parent.postMessage({ type: e.data.type, message: e.data.message.slice(0, 500) }, '*'); else if (e.data?.type === 'vibe:artifact:open' && typeof e.data.url === 'string' && e.data.url.length <= 8192 && e.data.url.startsWith('https://')) parent.postMessage({ type: e.data.type, url: e.data.url }, '*'); else if (e.data?.type === 'vibe:artifact:resize' && Number.isFinite(e.data.height)) { if (/^rgb\\(\\d{1,3}, \\d{1,3}, \\d{1,3}\\)$/.test(e.data.background)) document.documentElement.style.setProperty('--canvas', e.data.background); else document.documentElement.style.removeProperty('--canvas'); parent.postMessage({ type: e.data.type, height: Math.max(0, Math.min(10000, e.data.height)) }, '*'); } });</script><iframe title="Artifact document" sandbox="allow-scripts" referrerpolicy="no-referrer" srcdoc="${escape(inner)}"></iframe>`;
}
