import { describe, expect, it, vi } from 'vitest';
import {
  attachZoomGestures,
  clampView,
  wheelView,
  zoomAbout,
} from './ZoomPane';

describe('ZoomPane geometry', () => {
  it('keeps the anchor point fixed while scaling and clamps the scale', () => {
    const zoomed = zoomAbout({ s: 1, x: 0, y: 0 }, 2, 100, 50);
    expect(zoomed).toEqual({ s: 2, x: -100, y: -50 });
    // The content point under the anchor (100, 50) is still under it.
    expect(zoomed.x + zoomed.s * 100).toBe(100);
    expect(zoomAbout({ s: 8, x: -10, y: -20 }, 3, 30, 30)).toEqual({
      s: 8,
      x: -10,
      y: -20,
    });
    expect(zoomAbout({ s: 2, x: -100, y: -50 }, 0.1, 100, 50)).toEqual({
      s: 1,
      x: 0,
      y: 0,
    });
  });

  it('centers content that fits and bounds content that overflows', () => {
    expect(clampView({ s: 1, x: -999, y: 999 }, 200, 100, 400, 400)).toEqual({
      s: 1,
      x: 100,
      y: 150,
    });
    expect(clampView({ s: 2, x: 50, y: -1000 }, 300, 300, 400, 400)).toEqual({
      s: 2,
      x: 0,
      y: -200,
    });
  });

  it('pans on two-finger scroll and zooms only on a pinch', () => {
    const view = { s: 2, x: -100, y: -100 };
    const scroll = { deltaX: 10, deltaY: 20, deltaMode: 0, ctrlKey: false };
    expect(wheelView(view, scroll, 50, 50)).toEqual({ s: 2, x: -110, y: -120 });
    expect(wheelView(view, { ...scroll, deltaMode: 1 }, 50, 50)).toEqual({
      s: 2,
      x: -260,
      y: -420,
    });
    const pinch = wheelView(
      { s: 1, x: 0, y: 0 },
      { deltaX: 0, deltaY: -10, deltaMode: 0, ctrlKey: true },
      50,
      50
    );
    expect(pinch.s).toBeCloseTo(Math.exp(0.1));
    // A mouse ctrl+wheel notch is capped instead of jumping 2.7x.
    const notch = wheelView(
      { s: 1, x: 0, y: 0 },
      { deltaX: 0, deltaY: -100, deltaMode: 0, ctrlKey: true },
      0,
      0
    );
    expect(notch.s).toBeCloseTo(Math.exp(0.5));
  });
});

describe('ZoomPane gestures', () => {
  // An 800x600 viewport filled by its content at 1x.
  function setup() {
    const disconnect = vi.fn();
    vi.stubGlobal(
      'ResizeObserver',
      class {
        observe() {}
        disconnect = disconnect;
      }
    );
    const listeners = new Map<string, (event: object) => void>();
    const viewport = {
      clientWidth: 800,
      clientHeight: 600,
      getBoundingClientRect: () => ({ left: 0, top: 0 }),
      setPointerCapture() {},
      addEventListener: (type: string, listener: (event: object) => void) =>
        listeners.set(type, listener),
      removeEventListener: (type: string, listener: unknown) => {
        if (listeners.get(type) === listener) listeners.delete(type);
      },
    };
    const content = {
      offsetWidth: 800,
      offsetHeight: 600,
      style: { transform: '' },
    };
    const detach = attachZoomGestures(
      viewport as unknown as HTMLElement,
      content as unknown as HTMLElement
    );
    const fire = (type: string, init: object = {}) =>
      listeners.get(type)!({ type, preventDefault() {}, ...init });
    // Untouched content has no transform yet: 1x at the origin.
    const view = () => {
      const [x = 0, y = 0, s = 1] = (
        content.style.transform.match(/-?[\d.]+/g) ?? []
      ).map(Number);
      return { x, y, s };
    };
    const expectView = (x: number, y: number, s: number) => {
      const actual = view();
      expect(actual.x).toBeCloseTo(x);
      expect(actual.y).toBeCloseTo(y);
      expect(actual.s).toBeCloseTo(s);
    };
    return { listeners, detach, fire, view, expectView, disconnect };
  }
  const at = { clientX: 400, clientY: 300 };

  it('zooms a Safari pinch once even though ctrl+wheel arrives too', () => {
    const { fire, view, expectView } = setup();
    fire('gesturestart', { scale: 1, ...at });
    fire('gesturechange', { scale: 1.5, ...at });
    fire('wheel', {
      ctrlKey: true,
      deltaX: 0,
      deltaY: -50,
      deltaMode: 0,
      ...at,
    });
    fire('gesturechange', { scale: 2, ...at });
    fire('gestureend', { scale: 2, ...at });
    // Exactly 2x, with the point under the pointer kept in place.
    expectView(-400, -300, 2);
    // After the gesture, ctrl+wheel (Chrome, Firefox) zooms again.
    fire('wheel', {
      ctrlKey: true,
      deltaX: 0,
      deltaY: -10,
      deltaMode: 0,
      ...at,
    });
    expect(view().s).toBeCloseTo(2 * Math.exp(0.1));
  });

  it('leaves a touch pinch to the pointers and centers a gesture without a position', () => {
    const { fire, view, expectView } = setup();
    for (const pointerId of [1, 2])
      fire('pointerdown', {
        pointerId,
        pointerType: 'touch',
        clientX: 300 + pointerId * 100,
        clientY: 300,
      });
    fire('gesturestart', { scale: 1, ...at });
    fire('gesturechange', { scale: 2, ...at });
    expect(view().s).toBe(1);
    for (const pointerId of [1, 2])
      fire('pointercancel', { pointerId, clientX: 0, clientY: 0 });
    fire('gestureend', { scale: 2 });
    fire('gesturestart', { scale: 1 });
    fire('gesturechange', { scale: 2 });
    expectView(-400, -300, 2);
  });

  it('pans on two-finger scroll and removes every listener on cleanup', () => {
    const { fire, view, expectView, detach, listeners, disconnect } = setup();
    fire('wheel', {
      ctrlKey: true,
      deltaX: 0,
      deltaY: -50,
      deltaMode: 0,
      clientX: 0,
      clientY: 0,
    });
    const zoomed = view();
    fire('wheel', {
      ctrlKey: false,
      deltaX: 30,
      deltaY: 40,
      deltaMode: 0,
      ...at,
    });
    expectView(zoomed.x - 30, zoomed.y - 40, zoomed.s);
    detach();
    expect(listeners.size).toBe(0);
    expect(disconnect).toHaveBeenCalled();
  });
});
