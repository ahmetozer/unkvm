// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

import { describe, expect, it } from 'vitest';
import { KeyboardCore } from './keyboard';
import { codeFromKey, strokeFor, strokesFor } from './text';

const KEYS = ['KeyA', 'KeyC', 'ControlLeft', 'AltLeft', 'MetaLeft', 'ShiftLeft', 'Delete', 'Enter', 'CapsLock', 'Digit1', 'Space', 'Backspace'];
const id = (c: string) => KEYS.indexOf(c);

function rig() {
  const sent: number[][] = [];
  const kb = new KeyboardCore((m) => sent.push([...m]));
  kb.setKeymap(KEYS);
  const log = () => sent.map(([t, k, d]) => (t === 6 ? 'release-all' : `${KEYS[k]}${d ? '+' : '-'}`));
  return { kb, sent, log };
}

describe('sticky modifiers', () => {
  it('tap once holds the modifier for the next key only', () => {
    const { kb, log } = rig();
    kb.tapModifier('ControlLeft');
    expect(kb.stickyState().ControlLeft).toBe('once');
    kb.press('KeyC');
    expect(log()).toEqual(['ControlLeft+', 'KeyC+', 'KeyC-', 'ControlLeft-']);
    expect(kb.stickyState().ControlLeft).toBe('off');
  });
  it('tap twice locks; it survives keys; third tap releases', () => {
    const { kb, log } = rig();
    kb.tapModifier('AltLeft');
    kb.tapModifier('AltLeft');
    expect(kb.stickyState().AltLeft).toBe('locked');
    kb.press('KeyA');
    kb.press('KeyA');
    expect(log()).toEqual(['AltLeft+', 'KeyA+', 'KeyA-', 'KeyA+', 'KeyA-']);
    kb.tapModifier('AltLeft');
    expect(kb.stickyState().AltLeft).toBe('off');
    expect(log().at(-1)).toBe('AltLeft-');
  });
  it('several modifiers combine, tapping off before use releases', () => {
    const { kb, log } = rig();
    kb.tapModifier('ControlLeft');
    kb.tapModifier('AltLeft');
    kb.press('Delete');
    expect(log()).toEqual(['ControlLeft+', 'AltLeft+', 'Delete+', 'Delete-', 'ControlLeft-', 'AltLeft-']);
  });
  it('a hardware key also uses up a once-modifier', () => {
    const { kb, log } = rig();
    kb.tapModifier('ControlLeft');
    kb.physical('KeyC', true);
    expect(log()).toEqual(['ControlLeft+', 'KeyC+']);
    kb.physical('KeyC', false);
    expect(log()).toEqual(['ControlLeft+', 'KeyC+', 'KeyC-', 'ControlLeft-']);
  });
  it('modifier key events do not use up the sticky state', () => {
    const { kb } = rig();
    kb.tapModifier('ShiftLeft');
    kb.physical('MetaLeft', true);
    kb.physical('MetaLeft', false);
    expect(kb.stickyState().ShiftLeft).toBe('once');
  });
  it('notifies subscribers', () => {
    const { kb } = rig();
    const seen: string[] = [];
    kb.subscribe((s) => seen.push(s.ControlLeft));
    kb.tapModifier('ControlLeft');
    kb.tapModifier('ControlLeft');
    kb.tapModifier('ControlLeft');
    expect(seen).toEqual(['off', 'once', 'locked', 'off']);
  });
});

describe('key state', () => {
  it('sends only changes and ignores unknown keys', () => {
    const { kb, log } = rig();
    expect(kb.key('KeyA', true)).toBe(true);
    expect(kb.key('KeyA', true)).toBe(false);
    expect(kb.key('Nope', true)).toBe(false);
    expect(kb.key('KeyC', false)).toBe(false);
    expect(log()).toEqual(['KeyA+']);
  });
  it('chord holds in order and releases in reverse (Ctrl+Alt+Del)', () => {
    const { kb, log } = rig();
    kb.chord(['ControlLeft', 'AltLeft', 'Delete']);
    expect(log()).toEqual(['ControlLeft+', 'AltLeft+', 'Delete+', 'Delete-', 'AltLeft-', 'ControlLeft-']);
  });
  it('chord with a sticky Ctrl already down does not press it twice', () => {
    const { kb, log } = rig();
    kb.tapModifier('ControlLeft');
    kb.chord(['ControlLeft', 'AltLeft', 'Delete']);
    expect(log().filter((x) => x === 'ControlLeft+').length).toBe(1);
    expect(kb.heldCodes()).toEqual([]);
  });
  it('release all clears held keys and sticky state and tells the server', () => {
    const { kb, log } = rig();
    kb.tapModifier('ControlLeft');
    kb.tapModifier('ControlLeft');
    kb.key('KeyA', true);
    kb.releaseAll();
    expect(log().at(-1)).toBe('release-all');
    expect(kb.heldCodes()).toEqual([]);
    expect(kb.stickyState().ControlLeft).toBe('off');
    // locally forgotten: a following up for KeyA is dropped
    expect(kb.key('KeyA', false)).toBe(false);
  });
  it('local-only release (socket lost) sends nothing', () => {
    const { kb, sent } = rig();
    kb.key('KeyA', true);
    const n = sent.length;
    kb.releaseAll(false);
    expect(sent.length).toBe(n);
  });
  it('CapsLock is a full tap per down event, up is ignored', () => {
    const { kb, log } = rig();
    kb.physical('CapsLock', true);
    kb.physical('CapsLock', false);
    expect(log()).toEqual(['CapsLock+', 'CapsLock-']);
  });
  it('after Meta is released, held normal keys are released (macOS)', () => {
    const { kb, log } = rig();
    kb.physical('MetaLeft', true);
    kb.physical('KeyC', true);
    kb.physical('MetaLeft', false);
    kb.releaseNonModifiers();
    expect(log()).toEqual(['MetaLeft+', 'KeyC+', 'MetaLeft-', 'KeyC-']);
  });
  it('wire ids come from the keymap index', () => {
    const { kb, sent } = rig();
    kb.key('Delete', true);
    expect(sent[0]).toEqual([1, id('Delete'), 1]);
  });
});

describe('typing', () => {
  it('shifts only when needed', () => {
    const { kb, log } = rig();
    kb.type('a1');
    expect(log()).toEqual(['KeyA+', 'KeyA-', 'Digit1+', 'Digit1-']);
    const r = rig();
    r.kb.setKeymap(['KeyA', 'ShiftLeft']);
    r.kb.type('A');
    expect(r.sent.map((m) => m.join())).toEqual(['1,1,1', '1,0,1', '1,0,0', '1,1,0']);
  });
  it('does not shift again when Shift is held', () => {
    const { kb, log } = rig();
    kb.tapModifier('ShiftLeft');
    kb.type('1');
    expect(log()).toEqual(['ShiftLeft+', 'Digit1+', 'Digit1-', 'ShiftLeft-']);
  });
  it('Ctrl once + typed char gives a chord (soft keyboard path)', () => {
    const { kb, log } = rig();
    kb.tapModifier('ControlLeft');
    expect(kb.typeChar('c')).toBe(true);
    expect(log()).toEqual(['ControlLeft+', 'KeyC+', 'KeyC-', 'ControlLeft-']);
  });
  it('skips what the US layout lacks', () => {
    const { kb } = rig();
    expect(kb.type('aé')).toBe(1);
    expect(kb.typeChar('é')).toBe(false);
  });
});

describe('text tables', () => {
  it('maps US characters', () => {
    expect(strokeFor('a')).toEqual({ code: 'KeyA', shift: false });
    expect(strokeFor('A')).toEqual({ code: 'KeyA', shift: true });
    expect(strokeFor('!')).toEqual({ code: 'Digit1', shift: true });
    expect(strokeFor('_')).toEqual({ code: 'Minus', shift: true });
    expect(strokeFor('"')).toEqual({ code: 'Quote', shift: true });
    expect(strokeFor('\\')).toEqual({ code: 'Backslash', shift: false });
    expect(strokeFor('|')).toEqual({ code: 'Backslash', shift: true });
    expect(strokeFor('\n')).toEqual({ code: 'Enter', shift: false });
    expect(strokeFor('ü')).toBeNull();
  });
  it('every printable ASCII character has a stroke', () => {
    for (let c = 0x20; c < 0x7f; c++) expect(strokeFor(String.fromCharCode(c)), String.fromCharCode(c)).not.toBeNull();
  });
  it('CRLF counts as one Enter', () => {
    expect(strokesFor('a\r\nb').strokes.map((s) => s.code)).toEqual(['KeyA', 'Enter', 'KeyB']);
  });
  it('key-name fallback', () => {
    expect(codeFromKey('Backspace')).toBe('Backspace');
    expect(codeFromKey('a')).toBeNull();
  });
});
