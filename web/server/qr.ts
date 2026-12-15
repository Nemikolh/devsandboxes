// A QR code for a terminal: two module rows per line (`▀`, the top row as foreground), with
// explicit black and white so a dark terminal theme can't invert it.

import { encode } from 'uqr';

const BLACK = 0;
const WHITE = 15;

export function terminalQr(text: string): string {
  const { data } = encode(text, { border: 2 });
  const lines: string[] = [];
  for (let y = 0; y < data.length; y += 2) {
    let line = '';
    for (let x = 0; x < data[y].length; x++) {
      const top = data[y][x] ? BLACK : WHITE;
      const bottom = data[y + 1]?.[x] ? BLACK : WHITE;
      line += `\x1b[38;5;${top}m\x1b[48;5;${bottom}m▀`;
    }
    lines.push(`${line}\x1b[0m`);
  }
  return lines.join('\n');
}
