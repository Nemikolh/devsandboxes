import type { NetworkInterfaceInfo } from 'node:os';
import { describe, expect, it } from 'vitest';
import { lanAddress, ownAddresses } from './network.ts';

const v4 = (address: string, internal = false) =>
  ({ address, family: 'IPv4', internal, netmask: '', mac: '', cidr: null }) as NetworkInterfaceInfo;
const v6 = (address: string) =>
  ({ address, family: 'IPv6', internal: false, netmask: '', mac: '', cidr: null, scopeid: 0 }) as NetworkInterfaceInfo;

describe('ownAddresses', () => {
  it('lists every address as a Host header names it, IPv6 bracketed without its zone', () => {
    const got = ownAddresses({ lo0: [v4('127.0.0.1', true)], en0: [v4('192.168.0.237'), v6('FE80::1%en0')] });
    expect([...got]).toEqual(['127.0.0.1', '192.168.0.237', '[fe80::1]']);
  });
});

describe('lanAddress', () => {
  it('prefers a private IPv4 over a public one, and skips loopback', () => {
    expect(lanAddress({ lo0: [v4('127.0.0.1', true)], utun: [v4('100.64.1.2')], en0: [v4('192.168.0.237')] })).toBe(
      '192.168.0.237',
    );
    expect(lanAddress({ en0: [v4('172.20.1.5')], en1: [v4('10.0.0.3')] })).toBe('172.20.1.5');
    expect(lanAddress({ utun: [v4('100.64.1.2')] })).toBe('100.64.1.2');
    expect(lanAddress({ lo0: [v4('127.0.0.1', true)], en0: [v6('fe80::1')] })).toBeNull();
  });
});
