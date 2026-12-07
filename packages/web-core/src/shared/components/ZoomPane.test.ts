import { describe, expect, it } from 'vitest';
import { clampView, wheelView, zoomAbout } from './ZoomPane';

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
