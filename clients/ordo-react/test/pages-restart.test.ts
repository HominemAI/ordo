/**
 * A listing that starts again while a read is on its way.
 *
 * The door here holds each answer until the test lets it go, so the order a
 * slow network produces once in a hundred runs is the order every time.
 */
import { afterEach, describe, expect, it } from 'vitest';
import { StrictMode, createElement, useEffect } from 'react';
import { act, create, type ReactTestRenderer, type TestRendererOptions } from 'react-test-renderer';
import type { Params } from '../src/client.js';
import { OrdoProvider } from '../src/hooks/context.js';
import { useOpPages, type UseOpPages } from '../src/hooks/useOpPages.js';
import { LiveDoor, mount, settle, until, type Mounted } from './live-door.js';

const TASKS = 'std.tasks.list';
const titles = (m: Mounted<UseOpPages>) => m.result.current.rows.map((r) => (r as { title: string }).title);
const rows = (...names: string[]) => ({ body: { rows: names.map((title, i) => ({ id: `task_${i + 1}`, title })) } });

let mounted: Mounted<UseOpPages> | null = null;
afterEach(() => {
  mounted?.unmount();
  mounted = null;
});

/** A door whose answers are decided when asked and arrive when released. */
class HeldDoor extends LiveDoor {
  hold = false;
  readonly held: (() => void)[] = [];
  /** The cursor of the call being answered. */
  cursor: string | undefined;
  readonly slow: typeof globalThis.fetch = async (input, init) => {
    this.cursor = (init?.headers as Record<string, string> | undefined)?.['X-Ordo-Page'];
    const answer = await this.fetch(input, init);
    if (this.hold && new URL(String(input)).pathname.startsWith('/op/')) {
      await new Promise<void>((go) => this.held.push(go));
    }
    return answer;
  };
}

async function listing(door: HeldDoor, options: () => { params?: Params } = () => ({})): Promise<Mounted<UseOpPages>> {
  const m = await mount(() => useOpPages(TASKS, options()) as UseOpPages, {
    client: door.client({ fetch: door.slow }),
    live: { paceMs: 0 },
  });
  mounted = m;
  await until(() => door.live.length === 1);
  return m;
}

/** A listing on screen, on the stream, with nothing left in flight. */
async function shown(door: HeldDoor, options?: () => { params?: Params }): Promise<Mounted<UseOpPages>> {
  const m = await listing(door, options);
  door.ready();
  await until(() => m.result.current.live?.state === 'open' && m.result.current.rows.length > 0);
  await settle(5);
  door.hold = true;
  return m;
}

describe('a listing started again while a read is in flight', () => {
  it('drops the answer asked for before the restart', async () => {
    let now = 'no file';
    const door = new HeldDoor();
    door.answer = () => rows(now).body;
    const m = await shown(door);

    // A live signal starts a read, and the door answers it before the write.
    door.invalidate(TASKS);
    await until(() => door.held.length === 1, 'the live read');
    // The write lands, and the page asks for the listing again.
    now = 'with file';
    m.result.current.restart();
    await settle();
    m.result.current.more();
    await until(() => door.held.length === 2, 'a read made after the restart');

    door.held[0]!();
    await settle(5);
    expect(titles(m)).toEqual([]);
    expect(m.result.current.loading).toBe(true);
    door.held[1]!();
    await until(() => !m.result.current.loading);
    expect(titles(m)).toEqual(['with file']);
  });

  it('does not show the old answer as the new listing', async () => {
    let now = 'no file';
    const door = new HeldDoor();
    door.answer = () => rows(now).body;
    const m = await shown(door);
    door.invalidate(TASKS);
    await until(() => door.held.length === 1, 'the live read');
    now = 'with file';
    m.result.current.restart();
    await settle();
    expect(titles(m)).toEqual([]);
    // Answered before the write, arriving after the restart.
    door.held[0]!();
    await settle(5);
    expect(titles(m)).toEqual([]);
    expect(m.result.current.hasMore).toBe(true);
  });

  it('ends a walk to the end that was under way', async () => {
    const door = new HeldDoor();
    door.answer = () => rows('one').body;
    const m = await shown(door);
    // A listing with no end: only the restart can stop the walk.
    door.answer = () => ({ ...rows('row').body, next: 'c' });
    m.result.current.restart();
    await settle();
    m.result.current.exhaust(50);
    await until(() => door.held.length === 1, 'the walk');
    m.result.current.restart();
    await settle();
    const asked = door.calls.length;
    door.hold = false;
    door.held[0]!();
    await settle(20);
    expect(door.calls.length).toBe(asked);
    expect(titles(m)).toEqual([]);
  });

  it('restart() then more() at once reads page one', async () => {
    let now = 'old';
    const door = new HeldDoor();
    door.answer = () => rows(now).body;
    const m = await shown(door);
    door.hold = false;
    now = 'new';
    m.result.current.restart();
    m.result.current.more();
    await until(() => titles(m)[0] === 'new');
    expect(titles(m)).toEqual(['new']);
  });

  it('changed params never show the rows of the earlier params', async () => {
    let status = 'open';
    const door = new HeldDoor();
    door.answer = (url) => rows(url.searchParams.get('status') ?? 'none').body;
    const m = await shown(door, () => ({ params: { status } }));
    expect(titles(m)).toEqual(['open']);

    door.invalidate(TASKS);
    await until(() => door.held.length === 1, 'the live read');
    status = 'done';
    await m.rerender();
    await until(() => door.held.length === 2, 'a read with the new params');
    door.held[1]!();
    await until(() => titles(m).length === 1);
    door.held[0]!();
    await settle(5);
    expect(titles(m)).toEqual(['done']);
  });
});

describe('strict mode', () => {
  it('effects run twice on mount, and the first page still shows', async () => {
    const door = new LiveDoor();
    door.answer = () => rows('one').body;
    let seen: UseOpPages | null = null;
    const Probe = () => {
      seen = useOpPages(TASKS) as UseOpPages;
      return null;
    };
    let root!: ReactTestRenderer;
    await act(async () => {
      root = create(
        createElement(StrictMode, null, createElement(OrdoProvider, { client: door.client() }, createElement(Probe))),
        { createNodeMock: () => null, unstable_isConcurrent: true } as TestRendererOptions,
      );
    });
    await until(() => seen?.rows.length === 1, 'the first page');
    act(() => root.unmount());
  });
});

describe('a live signal during the first page', () => {
  it('is read after it, not lost', async () => {
    let now = 'before';
    const door = new HeldDoor();
    door.answer = () => rows(now).body;
    const m = await shown(door);
    m.result.current.restart();
    await settle();
    m.result.current.more();
    await until(() => door.held.length === 1, 'page one');
    now = 'after';
    door.invalidate(TASKS);
    await settle(5);
    door.hold = false;
    door.held[0]!();
    await until(() => titles(m)[0] === 'after', 'the read the signal asked for');
  });
});

/** A door with four pages of one row each. */
function paged(): HeldDoor {
  const door = new HeldDoor();
  door.hold = true;
  door.answer = () => {
    const at = Number(door.cursor ?? '1');
    return { rows: [{ id: `task_${at}`, title: `p${at}` }], ...(at < 4 ? { next: String(at + 1) } : {}) };
  };
  return door;
}

/** What an app that wants every row writes: ask while there is more and nothing is loading. */
function useWhole(walk: 'more' | 'exhaust'): UseOpPages {
  const q = useOpPages(TASKS) as UseOpPages;
  const ask = q[walk];
  useEffect(() => {
    if (!q.loading && q.hasMore && !q.refusal) ask();
  }, [q.loading, q.hasMore, q.refusal, ask]);
  return q;
}

describe('a caller that follows loading and hasMore', () => {
  for (const walk of ['more', 'exhaust'] as const) {
    it(`reaches the last page by ${walk}() when the stream opens during page one`, async () => {
      const door = paged();
      const m = await mount(() => useWhole(walk), { client: door.client({ fetch: door.slow }), live: { paceMs: 0 } });
      mounted = m;
      await until(() => door.live.length === 1 && door.held.length === 1, 'page one');
      door.ready();
      await until(() => m.result.current.live?.state === 'open');
      // One answer at a time, so each caller's effect runs between two reads.
      for (let i = 0; i < 40; i++) {
        door.held.shift()?.();
        await settle();
      }
      expect(titles(m)).toEqual(['p1', 'p2', 'p3', 'p4']);
      expect(m.result.current.hasMore).toBe(false);
      expect(m.result.current.loading).toBe(false);
    });
  }

  it('reaches the last page when signals keep arriving', async () => {
    const door = paged();
    const m = await mount(() => useWhole('more'), { client: door.client({ fetch: door.slow }), live: { paceMs: 0 } });
    mounted = m;
    await until(() => door.live.length === 1 && door.held.length === 1, 'page one');
    door.ready();
    await until(() => m.result.current.live?.state === 'open');
    for (let i = 0; i < 60; i++) {
      door.invalidate(TASKS);
      await settle(1);
      door.held.shift()?.();
      await settle();
    }
    expect(titles(m)).toEqual(['p1', 'p2', 'p3', 'p4']);
  });
});

describe('asked for during a live reload', () => {
  /** Page one of four on screen, and a live reload of it held at the door. */
  async function reloading(door: HeldDoor): Promise<Mounted<UseOpPages>> {
    door.hold = false;
    const m = await shown(door);
    door.invalidate(TASKS);
    await until(() => door.held.length === 1, 'the reload');
    return m;
  }

  for (const order of [
    ['exhaust', 'more'],
    ['more', 'exhaust'],
  ] as const) {
    it(`${order.join('() then ')}() reads to the last page`, async () => {
      const door = paged();
      const m = await reloading(door);
      for (const ask of order) m.result.current[ask]();
      door.hold = false;
      door.held[0]!();
      await settle(20);
      expect(titles(m)).toEqual(['p1', 'p2', 'p3', 'p4']);
      expect(m.result.current.loading).toBe(false);
    });
  }

  it('a walk given up before it began leaves the page asked for', async () => {
    const door = paged();
    const m = await reloading(door);
    const stop = new AbortController();
    m.result.current.exhaust(undefined, { signal: stop.signal });
    m.result.current.more();
    stop.abort();
    door.hold = false;
    door.held[0]!();
    await settle(20);
    expect(titles(m)).toEqual(['p1', 'p2']);
    expect(m.result.current.loading).toBe(false);
  });

  it('a refused reload drops the page asked for, and loading ends', async () => {
    const door = paged();
    door.hold = false;
    const m = await shown(door);
    // The reload is refused; a page read after it would be answered.
    door.answer = null;
    door.reply(
      { status: 403, body: { error: { code: 'access_denied', message: 'no' } } },
      { body: { rows: [{ id: 'task_2', title: 'p2' }] } },
    );
    door.invalidate(TASKS);
    await until(() => door.held.length === 1, 'the reload');
    const asked = door.calls.length;
    m.result.current.more();
    await settle();
    expect(m.result.current.loading).toBe(true);
    door.hold = false;
    door.held[0]!();
    await settle(20);
    expect(m.result.current.refusal?.class).toBe('access_denied');
    expect(m.result.current.loading).toBe(false);
    expect(door.calls.length).toBe(asked);
  });
});
