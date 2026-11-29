import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  focusPrimaryWhenReady,
  handleDialogEnter,
  isLayeredAbove,
  keepDialogFocusOnLayerClose,
  restoreDialogFocus,
} from '@vibe/ui/lib/dialog-keyboard';

// The web-core test env is `node` with no DOM: stub only what each helper
// reads, matching restoreDialogFocus.test.
const body = { tagName: 'BODY' };

afterEach(() => vi.unstubAllGlobals());

describe('keepDialogFocusOnLayerClose', () => {
  const dialog = (contains = false) => ({
    closest: () => null,
    contains: () => contains,
  });
  const focusIn = (dlg: unknown) => ({
    closest: (sel: string) => (sel === '[role="dialog"]' ? dlg : null),
  });
  const layer = (attrs: Record<string, string>) => ({
    id: attrs.id ?? '',
    getAttribute: (name: string) => attrs[name] ?? null,
  });
  const closeEvent = (currentTarget: unknown) =>
    ({
      currentTarget,
      defaultPrevented: false,
      preventDefault: vi.fn(),
    }) as unknown as Event;

  it('lets the layer refocus its trigger when no dialog took focus', () => {
    vi.stubGlobal('document', { activeElement: body, body });
    const event = closeEvent(layer({ role: 'menu' }));
    const onCloseAutoFocus = vi.fn();
    keepDialogFocusOnLayerClose(event, onCloseAutoFocus);
    expect(onCloseAutoFocus).toHaveBeenCalledWith(event);
    expect(event.preventDefault).not.toHaveBeenCalled();
  });

  it('keeps focus in the dialog a menu item opened, and hands the dialog the menu trigger to restore to', () => {
    // Radix only sets the trigger's aria-controls while open; the menu content
    // is labelled by its trigger.
    const trigger = { isConnected: true, focus: vi.fn(), closest: () => null };
    const dlg = dialog();
    vi.stubGlobal('document', {
      activeElement: focusIn(dlg),
      body,
      getElementById: (id: string) => (id === 'trigger' ? trigger : null),
    });
    const event = closeEvent(
      layer({ role: 'menu', 'aria-labelledby': 'trigger' })
    );
    keepDialogFocusOnLayerClose(event);
    expect(event.preventDefault).toHaveBeenCalled();

    // The dialog closes: its own opener (the menu item) is gone with the menu.
    vi.stubGlobal('document', { activeElement: body, body });
    restoreDialogFocus(null, dlg as unknown as Element);
    expect(trigger.focus).toHaveBeenCalledWith({ preventScroll: true });
  });

  it('finds a select or popover trigger through aria-controls', () => {
    const trigger = { isConnected: true, focus: vi.fn(), closest: () => null };
    const dlg = dialog();
    vi.stubGlobal('CSS', { escape: (s: string) => s });
    vi.stubGlobal('document', {
      activeElement: focusIn(dlg),
      body,
      querySelector: (sel: string) =>
        sel === '[aria-controls="radix-:r1:"]' ? trigger : null,
    });
    keepDialogFocusOnLayerClose(
      closeEvent(layer({ role: 'listbox', id: 'radix-:r1:' }))
    );
    vi.stubGlobal('document', { activeElement: body, body });
    restoreDialogFocus(null, dlg as unknown as Element);
    expect(trigger.focus).toHaveBeenCalled();
  });

  it('ignores a menu that lives inside the dialog itself', () => {
    const trigger = { isConnected: true, focus: vi.fn(), closest: () => null };
    const dlg = dialog(true);
    vi.stubGlobal('document', {
      activeElement: focusIn(dlg),
      body,
      getElementById: () => trigger,
    });
    const event = closeEvent(
      layer({ role: 'menu', 'aria-labelledby': 'trigger' })
    );
    keepDialogFocusOnLayerClose(event);
    expect(event.preventDefault).toHaveBeenCalled();
    vi.stubGlobal('document', { activeElement: body, body });
    restoreDialogFocus(null, dlg as unknown as Element);
    expect(trigger.focus).not.toHaveBeenCalled();
  });

  it('returns focus to a select trigger when its parent dialog reclaimed focus', () => {
    const trigger = { isConnected: true, focus: vi.fn(), closest: () => null };
    const dlg = { contains: () => true, closest: () => dlg };
    vi.stubGlobal('CSS', { escape: (s: string) => s });
    vi.stubGlobal('document', {
      activeElement: dlg,
      body,
      querySelector: () => trigger,
    });
    const event = closeEvent(layer({ role: 'listbox', id: 'select-options' }));
    keepDialogFocusOnLayerClose(event);
    expect(event.preventDefault).not.toHaveBeenCalled();
  });
});

describe('isLayeredAbove', () => {
  // <body> holds #root (app), then portal roots in open order.
  type Node = { parentElement: Node | null; order: number };
  const bodyNode = { parentElement: null, order: 0 } as unknown as Node;
  const root = (order: number) => ({
    parentElement: bodyNode,
    order,
    compareDocumentPosition(other: Node) {
      return other.order > order ? 4 : 2; // FOLLOWING : PRECEDING
    },
  });
  const child = (parent: Node) => ({ parentElement: parent, order: -1 });

  it('treats later portals as above and the app tree as behind', () => {
    vi.stubGlobal('document', { body: bodyNode });
    const app = root(1);
    const dialog = root(2);
    const menu = root(3);
    const container = child(dialog) as unknown as Element;
    expect(isLayeredAbove(container, child(menu) as unknown as Element)).toBe(
      true
    );
    expect(isLayeredAbove(container, child(app) as unknown as Element)).toBe(
      false
    );
    expect(isLayeredAbove(container, child(dialog) as unknown as Element)).toBe(
      true
    );
  });
});

describe('focusPrimaryWhenReady', () => {
  // A dialog that opened with its confirm disabled (still loading).
  const setup = (type: string | null) => {
    const confirm = {
      disabled: true,
      getAttribute: (name: string) => (name === 'type' ? type : null),
      hasAttribute: () => false,
      focus: vi.fn(),
    };
    const listeners: Record<string, (event: unknown) => void> = {};
    const container = {
      querySelectorAll: (sel: string) =>
        sel === 'button' || (sel === 'button[type="submit"]' && type)
          ? [confirm]
          : [],
      addEventListener: (name: string, fn: (event: unknown) => void) => {
        listeners[name] = fn;
      },
      removeEventListener: vi.fn(),
    };
    let notify = () => {};
    let connected = false;
    const disconnect = vi.fn(() => {
      connected = false;
    });
    vi.stubGlobal(
      'MutationObserver',
      class {
        constructor(cb: () => void) {
          notify = () => connected && cb();
        }
        observe() {
          connected = true;
        }
        disconnect = disconnect;
      }
    );
    vi.stubGlobal('document', { activeElement: container, body });
    focusPrimaryWhenReady(container as unknown as HTMLElement);
    const enable = () => {
      confirm.disabled = false;
      notify();
    };
    return { confirm, container, listeners, enable, disconnect };
  };

  it('focuses the submit once it is enabled while the container holds focus', () => {
    const { confirm, enable, disconnect } = setup('submit');
    enable();
    expect(confirm.focus).toHaveBeenCalledWith({ preventScroll: true });
    expect(disconnect).toHaveBeenCalled();
  });

  it('gives up once something inside the dialog took focus', () => {
    const { confirm, container, listeners, enable } = setup('submit');
    listeners.focusin({ target: { tagName: 'INPUT' } });
    vi.stubGlobal('document', { activeElement: container, body });
    enable();
    expect(confirm.focus).not.toHaveBeenCalled();
  });

  it('does not treat a lone untyped button as the confirm', () => {
    const { confirm, enable } = setup(null);
    enable();
    expect(confirm.focus).not.toHaveBeenCalled();
  });
});

describe('handleDialogEnter', () => {
  const confirm = (type: string | null = 'submit') => ({
    disabled: false,
    getAttribute: (name: string) => (name === 'type' ? type : null),
    hasAttribute: () => false,
    click: vi.fn(),
  });
  const dialogWith = (primary: ReturnType<typeof confirm>, field = false) => ({
    querySelectorAll: (sel: string) =>
      sel === 'button' ||
      (sel === 'button[type="submit"]' &&
        primary.getAttribute('type') === 'submit')
        ? [primary]
        : [],
    querySelector: (sel: string) =>
      field && sel.includes('textarea') ? {} : null,
  });
  // `matches` lists the selectors the target's closest() hits.
  const target = (matches: string[]) => ({
    closest: (sel: string) =>
      sel.split(', ').some((part) => matches.includes(part)) ? {} : null,
  });
  const enter = (t: unknown, extra: Partial<KeyboardEvent> = {}) =>
    ({
      key: 'Enter',
      target: t,
      repeat: false,
      isComposing: false,
      metaKey: false,
      ctrlKey: false,
      altKey: false,
      shiftKey: false,
      preventDefault: vi.fn(),
      ...extra,
    }) as unknown as KeyboardEvent;
  const run = (event: KeyboardEvent, primary = confirm(), field = false) => {
    handleDialogEnter(
      event,
      dialogWith(primary, field) as unknown as HTMLElement
    );
    return primary;
  };

  it('presses the primary from the shell, a switch or <body>', () => {
    for (const t of [target([]), target(['[role="switch"]'])]) {
      const event = enter(t);
      expect(run(event).click).toHaveBeenCalled();
      expect(event.preventDefault).toHaveBeenCalled();
    }
  });

  it('leaves Enter to buttons, links and text fields', () => {
    for (const sel of ['button', 'a[href]', 'textarea', '[role="option"]']) {
      const event = enter(target([sel]));
      expect(run(event).click).not.toHaveBeenCalled();
      expect(event.preventDefault).not.toHaveBeenCalled();
    }
    const input = enter(
      target(['input:not([type="checkbox"]):not([type="radio"])'])
    );
    expect(run(input).click).not.toHaveBeenCalled();
  });

  it('does not press a lone untyped button, e.g. a transcript toggle', () => {
    const event = enter(target([]));
    expect(run(event, confirm(null)).click).not.toHaveBeenCalled();
    expect(event.preventDefault).not.toHaveBeenCalled();
  });

  it('leaves Enter alone in a dialog that has a field to type in', () => {
    const event = enter(target([]));
    expect(run(event, confirm(), true).click).not.toHaveBeenCalled();
    expect(event.preventDefault).not.toHaveBeenCalled();
  });

  it('never acts on a held Return, and stops it from pressing a button', () => {
    const onShell = enter(target([]), { repeat: true });
    expect(run(onShell).click).not.toHaveBeenCalled();
    const onButton = enter(target(['button']), { repeat: true });
    run(onButton);
    expect(onButton.preventDefault).toHaveBeenCalled();
  });

  it('ignores modified Enter and IME composition', () => {
    for (const extra of [{ shiftKey: true }, { isComposing: true }]) {
      expect(run(enter(target([]), extra)).click).not.toHaveBeenCalled();
    }
  });
});
