# Web dashboard decisions

The rules that shape the web dashboard, each with why and what was
rejected. How it works: [overview](overview.md).

## Local network in plain HTTP

The server listens on every interface and is reachable from any device
on the local network, in plain HTTP; terminals included.

- Why: the point is driving sandboxes, zidane included, from a phone on
  the same network, with nothing to install on either side.
- Cost: anyone who can watch the network (shared or public Wi-Fi) can
  take the session cookie in transit, and with it act on every sandbox,
  terminals included: a shell where the real tokens of the mounted
  credentials live. The dashboard is for a network you trust.
- Rejected: `127.0.0.1` only (no phone); an opt-in flag for the network
  (chosen against: the network is the common case); terminals off for
  network devices (chosen against: zidane on the phone is the goal);
  HTTPS with a self-signed certificate (phones warn, and a WebSocket to
  one is refused until the page's certificate is trusted by hand);
  Tailscale (`tailscale serve` gives HTTPS and keeps it to your devices,
  but needs Tailscale on both ends, and isn't installed everywhere).
- Code: `web/server/main.ts`, `hostAllowed`

## Terminals outlive their route

Each open tab's terminal (xterm.js and its WebSocket) lives in a store
outside the component tree; the terminal route attaches its element to
the page and detaches it on leaving. Only the shown terminal is in the
page.

- Why: switching tabs keeps the connection and the scrollback, with
  nothing to redraw. Remounting would reconnect on every switch: a
  reattach gets only the program's redraw (a shell redraws its prompt,
  not its scrollback), and before the helper held its redraw nudge, a
  blank screen.
- Rejected: every tab mounted and hidden in the page (all terminals
  stacked in one view, and xterm.js measures nothing in a hidden box, so
  a tab first shown hidden drew blank); a remount per switch (above).
- Code: `Terminals`, `LiveTerminal`, `TerminalView`

## One-time pairing codes

A phone gets in by scanning a QR code of a pairing link, not the run's
token: each code lets one browser in once, within 10 minutes, and sets
the same session cookie as the token.

- Why: a QR code is shown on a screen, where it can be photographed or
  seen; a code that is spent at first use and expires soon is worth
  nothing afterwards, while the token works until the server restarts.
- Rejected: the token in the QR (any later photo of the screen lets its
  holder in for the whole run); a code typed by hand (slower, and short
  enough to type is short enough to guess without rate limiting).
- Code: `Pairings`, `PAIRING_TTL_MS`
