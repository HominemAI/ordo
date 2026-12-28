import { act } from 'react-test-renderer';
import { afterEach, describe, expect, it } from 'vitest';
import { OrdoNetworkError } from '@hominemai/ordo-sdk/core/network.js';
import { useOpPages } from '../src/hooks/useOpPages.js';
import { useOpQuery } from '../src/hooks/useOpQuery.js';
import { MockDoor, client } from './harness.js';
import { mount, until, type Mounted } from './live-door.js';

/** A door that can be cut: `fetch` then rejects as a browser's does, or its body breaks. */
function cuttable() {
  const door = new MockDoor().always({ body: { rows: [{ id: 'task_1', title: 'Ship' }] } });
  const cut: { at: 'none' | 'request' | 'body' } = { at: 'none' };
  const fetch: typeof globalThis.fetch = async (input, init) => {
    if (cut.at === 'request') throw new TypeError('Failed to fetch');
    if (cut.at === 'body') {
      return new Response(new ReadableStream({ start: (c) => c.error(new TypeError('network error')) }));
    }
    return door.fetch(input, init);
  };
  return { cut, client: client(door, { fetch }) };
}

let mounted: Mounted<unknown> | null = null;
afterEach(() => {
  mounted?.unmount();
  mounted = null;
});

describe('a read that gets no answer is the hook’s error, not an unhandled rejection', () => {
  for (const at of ['request', 'body'] as const) {
    it(`useOpQuery, the ${at} failing: error is set, and the next answer clears it`, async () => {
      const door = cuttable();
      door.cut.at = at;
      const m = await mount(() => useOpQuery('std.tasks.list'), { client: door.client });
      mounted = m;
      await until(() => !m.result.current.loading, 'the fetch to end');
      expect(m.result.current.error).toBeInstanceOf(OrdoNetworkError);
      expect(m.result.current.error?.kind).toBe('unreachable');
      expect(m.result.current.refusal).toBeNull();

      door.cut.at = 'none';
      act(() => m.result.current.refetch());
      await until(() => m.result.current.rows.length === 1, 'the rows');
      expect(m.result.current.error).toBeNull();
    });
  }

  it('useOpPages: more() sets error, and asking again clears it', async () => {
    const door = cuttable();
    door.cut.at = 'request';
    const m = await mount(() => useOpPages('std.tasks.list'), { client: door.client });
    mounted = m;
    await until(() => m.result.current.error !== null, 'the error');
    expect(m.result.current.error).toBeInstanceOf(OrdoNetworkError);
    expect(m.result.current.loading).toBe(false);
    expect(m.result.current.hasMore).toBe(true);

    door.cut.at = 'none';
    act(() => m.result.current.more());
    await until(() => m.result.current.rows.length === 1, 'the rows');
    expect(m.result.current.error).toBeNull();
  });
});
