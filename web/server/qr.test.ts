import { encode } from 'uqr';
import { describe, expect, it } from 'vitest';
import { terminalQr } from './qr.ts';

describe('terminalQr', () => {
  it('draws two module rows per line, every cell black or white, each line reset', () => {
    const text = 'http://192.168.0.237:7690/pair?code=abc';
    const { data } = encode(text, { border: 2 });
    const lines = terminalQr(text).split('\n');
    expect(lines).toHaveLength(Math.ceil(data.length / 2));
    for (const line of lines) {
      expect(line.endsWith('\x1b[0m')).toBe(true);
      expect(line.match(/▀/g)).toHaveLength(data[0].length);
      expect([...line.matchAll(/\x1b\[[34]8;5;(\d+)m/g)].every((m) => m[1] === '0' || m[1] === '15')).toBe(true);
    }
  });

  it('decodes back to the matrix: the top row in the foreground, the bottom row in the background', () => {
    const text = 'http://192.168.0.237:7690/pair?code=abc';
    const { data } = encode(text, { border: 2 });
    const rows: boolean[][] = [];
    for (const line of terminalQr(text).split('\n')) {
      const cells = [...line.matchAll(/\x1b\[38;5;(\d+)m\x1b\[48;5;(\d+)m▀/g)];
      rows.push(cells.map((c) => c[1] === '0'), cells.map((c) => c[2] === '0'));
    }
    expect(rows.slice(0, data.length)).toEqual(data);
  });
});
