// This machine's addresses: the `Host` values the door accepts besides loopback names, and the
// one the pairing QR points a phone at.

import type { NetworkInterfaceInfo } from 'node:os';

export type Interfaces = NodeJS.Dict<NetworkInterfaceInfo[]>;

export function ownAddresses(interfaces: Interfaces): Set<string> {
  const out = new Set<string>();
  for (const info of Object.values(interfaces).flat()) {
    if (!info) continue;
    out.add(info.family === 'IPv6' ? `[${info.address.split('%')[0].toLowerCase()}]` : info.address);
  }
  return out;
}

export function lanAddress(interfaces: Interfaces): string | null {
  const v4 = Object.values(interfaces)
    .flat()
    .filter((i): i is NetworkInterfaceInfo => !!i && i.family === 'IPv4' && !i.internal)
    .map((i) => i.address);
  return v4.find(isPrivate) ?? v4[0] ?? null;
}

function isPrivate(address: string): boolean {
  const [a, b] = address.split('.').map(Number);
  return a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168);
}
