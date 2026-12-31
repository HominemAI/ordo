/**
 * A listing that starts again while a read is on its way.
 *
 * The door here holds each answer until the test lets it go, so the order a
 * slow network produces once in a hundred runs is the order every time.
 */
import { afterEach, describe, expect, it } from 'vitest';
import { StrictMode, createElement } from 'react';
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
  readonly slow: typeof globalThis.fetch = async (input, init) => {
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
