/**
 * The space at another deployment (`X-Ordo-Peer-Space`, owner 2026-12-06):
 * set per peer beside the client's own space, sent on every op call, kept
 * by `withSpace`, and checked before the wire.
 */

import { describe, expect, it } from 'vitest';

import { OrdoClient } from '../src/index.js';
import type { OpSpec } from '../src/index.js';
import { peerSpaceHeader, withPeerSpace } from '../src/core/peer-space.js';
import { MockDoor } from './harness.js';

const read = {
  op: 'myNotes',
  version: '0123456789abcdef',
  method: 'GET',
  kind: 'read',
  terminal: ['rows'],
  paged: false,
  singleRow: false,
  casParam: null,
  params: [],
  refusals: [],
  standingError: null,
  sync: null,
  refine: { tier: 'none', fields: [] },
  order: { keys: [], stated: false },
} as unknown as OpSpec;

describe('the space at a peer', () => {
  it('is not sent until the app names one', async () => {
    const door = new MockDoor();
    await door.client().request(read, {});
    expect(door.calls[0]!.headers['X-Ordo-Peer-Space']).toBeUndefined();
  });

  it('rides beside the space here, one pair per peer', async () => {
    const door = new MockDoor();
    const c = door.client().withPeerSpace('notes', 'spc_red').withPeerSpace('billing', 'acme');
    expect(c.space).toBe('spc_test');
    await c.request(read, {});
    expect(door.calls[0]!.headers['X-Ordo-Peer-Space']).toBe('billing=acme,notes=spc_red');
    expect(door.calls[0]!.headers['X-Ordo-Space']).toBe('spc_test');
  });

  it('is kept by withSpace and dropped by null', async () => {
    const door = new MockDoor();
    const red = door.client().withPeerSpace('notes', 'spc_red');
    expect(red.withSpace('spc_other').peerSpaces).toEqual({ notes: 'spc_red' });
    const back = red.withPeerSpace('notes', null);
    expect(back.peerSpaces).toEqual({});
    await back.request(read, {});
    expect(door.calls[0]!.headers['X-Ordo-Peer-Space']).toBeUndefined();
  });

  it('can be given at construction', () => {
    const c = new OrdoClient({ baseUrl: 'https://door.example', space: 's', peerSpaces: { notes: 'spc_blue' } });
    expect(peerSpaceHeader(c.peerSpaces)).toBe('notes=spc_blue');
  });

  it('refuses a name or an id the door would refuse, before the wire', () => {
    expect(() => withPeerSpace({}, 'Notes', 'spc_red')).toThrow(TypeError);
    expect(() => withPeerSpace({}, 'notes', 'spc red')).toThrow(/not a space id/);
    expect(() => withPeerSpace({}, 'notes', '')).toThrow(TypeError);
  });
});
