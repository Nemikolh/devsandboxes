import { describe, expect, it } from 'vitest';
import { keySequence, withCtrl } from './keys.ts';

describe('keySequence', () => {
  it("sends arrows in the application's cursor-key mode, so full-screen programs read them", () => {
    expect([keySequence('up', false), keySequence('left', false)]).toEqual(['\x1b[A', '\x1b[D']);
    expect([keySequence('up', true), keySequence('right', true)]).toEqual(['\x1bOA', '\x1bOC']);
  });

  it('sends the keys a phone keyboard lacks', () => {
    expect(['esc', 'tab', 'shift-tab', 'pgup', 'pgdn'].map((k) => keySequence(k as never, false))).toEqual([
      '\x1b',
      '\t',
      '\x1b[Z',
      '\x1b[5~',
      '\x1b[6~',
    ]);
  });
});

describe('withCtrl', () => {
  it('turns the next key into its control character, either case', () => {
    expect([withCtrl('c'), withCtrl('C'), withCtrl('n'), withCtrl('[')]).toEqual(['\x03', '\x03', '\x0e', '\x1b']);
    expect([withCtrl(' '), withCtrl('?')]).toEqual(['\x00', '\x7f']);
  });

  it('leaves what has no control form, and pasted text, as typed', () => {
    expect([withCtrl('1'), withCtrl('é'), withCtrl('ls')]).toEqual(['1', 'é', 'ls']);
  });
});
