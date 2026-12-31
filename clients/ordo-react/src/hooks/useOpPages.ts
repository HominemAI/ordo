/**
 * `useOpPages(op)` — a keyset listing with cursor state.
 *
 * `hasMore` is `next !== undefined`. It is never `rows.length > 0`, and the
 * empty state is `empty && !hasMore` — a listing that returned an empty first
 * page while `next` was set is *not* empty, it is narrow (§7).
 */

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { OrdoNetworkError } from '@hominemai/ordo-sdk/core/network.js';
import type { Params, Row } from '../client.js';
import { isRevoking, isSyncable, type DeviceFallback } from '../device.js';
import type { LiveStatus } from '../live.js';
import { collectAll, emptyPageState, nextPage, sameRows, type PageState } from '../pages.js';
import type { Refusal } from '../refusal.js';
import {
  refinementSurface,
  resolveRefine,
  type AnyFields,
  type OpRef,
  type Picked,
  type RefineInput,
  type RefinementSurface,
} from '../refine.js';
import { useOrdoRuntime } from './context.js';
import { useDevice, type UseDeviceOptions } from './useDevice.js';
import { useLive, type UseLiveOptions } from './useLive.js';

export interface UseOpPagesOptions<F = AnyFields, K extends string = string> extends UseLiveOptions, UseDeviceOptions {
  readonly params?: Params;
  /**
   * A filter over the op's own outputs: the wire shape, or a callback over
   * the field proxy. Every page, and every live reload, carries it.
   */
  readonly refine?: RefineInput<F>;
  /** Keep only these fields; the row type narrows to `Pick<R, K>`. */
  readonly pick?: readonly K[];
  readonly enabled?: boolean;
  /** Fetch the first page on mount. Default true. */
  readonly autoFirstPage?: boolean;
}

export interface ExhaustOptions {
  readonly signal?: AbortSignal;
  /** Pages between two updates of the rows on screen; `DEFAULT_PUBLISH_EVERY` (10) by default. */
  readonly publishEvery?: number;
}

/** What was asked for during a live reload, to run when it ends. */
interface Owed {
  readonly page?: true;
  readonly walk?: { readonly maxPages: number | undefined; readonly options: ExhaustOptions };
}

export interface UseOpPages<R = Row> {
  readonly rows: readonly R[];
  /** Changes every time `rows` does, even when `rows` keeps its reference as `more()` appends. */
  readonly version: number;
  readonly state: PageState<R>;
  readonly hasMore: boolean;
  /** The *iteration* produced nothing and there is nothing left. */
  readonly empty: boolean;
  readonly loading: boolean;
  readonly refusal: Refusal | null;
  /**
   * The last read got no answer (`timeout`, `unreachable`, `blocked`), or
   * `null`. The rows already shown stay; `more()` asks again, and the next
   * answer clears it. Always `null` from the device.
   */
  readonly error: OrdoNetworkError | null;
  /**
   * True when {@link refusal} is a revocation (`access_denied`, `access_guard`
   * or `delegation_required`): this caller may no longer have these rows. The
   * hook shows none, and a synced op's rows are gone from the device with the
   * replica poisoned. The class is in `refusal.class`.
   */
  readonly revoked: boolean;
  /**
   * A stale cursor was dropped and the listing restarted. Distinct from a
   * CAS conflict: no data disagreed, the op's version moved under the token.
   */
  readonly restarted: Refusal | null;
  readonly stale: boolean;
  /**
   * Fetch the next page. No-op once `hasMore` is false, or while a page is in
   * flight. Asked during a live reload, it is read after it, and `loading`
   * is true until then.
   */
  readonly more: () => void;
  /**
   * Drop the rows and the cursor, and start again from page one: `more()`
   * reads it. A read in flight is let go, so no answer asked for before the
   * restart is shown after it.
   */
  readonly restart: () => void;
  /**
   * Page to exhaustion: stops only on a missing `next`. The rows so far show
   * every `publishEvery` pages; a signal stops the walk with what it has. A
   * call while a page is in flight does nothing; one during a live reload
   * runs after it. `restart()` ends the walk.
   */
  readonly exhaust: (maxPages?: number, options?: ExhaustOptions) => void;
  readonly refinement: RefinementSurface;
  /**
   * Where the rows came from. The device answers the whole result at once,
   * so `hasMore` is false and `more()` does nothing when it does.
   */
  readonly source: 'network' | 'device';
  /** Why a read went to the network although a device copy is configured. */
  readonly deviceFallback: DeviceFallback | null;
  readonly deviceFallbackReason: string | null;
  /** False while a device answer may still be partial. Always true from the network. */
  readonly complete: boolean;
  /** The live subscription's state, or `null` when the hook is not following. */
  readonly live: LiveStatus | null;
}

/** As `useOpQuery`: an {@link OpRef} types the `refine` callback, `pick` and the rows. */
export function useOpPages<R = Row, F = AnyFields, K extends keyof R & string = keyof R & string>(
  opName: OpRef<R, F> | string,
  options: UseOpPagesOptions<F, K> = {},
): UseOpPages<Picked<R, K>> {
  return useOpPagesRows<Picked<R, K>>(opName, options as UseOpPagesOptions<unknown, string>);
}

function useOpPagesRows<R>(opName: string, options: UseOpPagesOptions<unknown, string>): UseOpPages<R> {
  const { client, device: deviceCopy } = useOrdoRuntime();
  const op = useMemo(() => client.iface.requireOp(opName), [client, opName]);
  const { params, enabled = true, autoFirstPage = true } = options;
  // The typed form becomes the wire shape, keyed by content (see useOpQuery).
  const resolved = resolveRefine(options.refine, options.pick);
  const refineKey = JSON.stringify(resolved ?? null);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  const refine = useMemo(() => resolved, [refineKey]);
  const answer = useDevice<R>(op, params, refine, enabled, options);
  const onDevice = answer.plan.use;
  const signal = useLive(op, params, enabled && !onDevice, options, refine);

  const [state, setShown] = useState<PageState<R>>(() => emptyPageState<R>());
  const [loading, setLoading] = useState(false);
  const [refusal, setRefusal] = useState<Refusal | null>(null);
  const [restarted, setRestarted] = useState<Refusal | null>(null);
  const [error, setError] = useState<OrdoNetworkError | null>(null);

  const key = useMemo(() => JSON.stringify([params ?? null, refine ?? null]), [params, refine]);
  // The listing as last set, which a render may not have shown yet. A read
  // that ends and starts the next one in the same turn needs this one.
  const stateRef = useRef(state);
  const setState = useCallback((next: PageState<R>) => {
    stateRef.current = next;
    setShown(next);
  }, []);
  /** The read in flight, or `null`. An answer to any other read is dropped. */
  const reading = useRef<AbortController | null>(null);
  /**
   * Whether that read is a live reload, which does not show as `loading`. A
   * page asked for meanwhile is `owed`, and read when the reload ends: a
   * caller that follows `loading` would never know to ask again.
   */
  const reloading = useRef(false);
  const owed = useRef<Owed>({});

  const call = useMemo(() => ({ params: params ?? {}, refine }), [params, refine]);

  const dirty = useRef(false);
  const reloadRef = useRef<() => void>(() => undefined);
  const moreRef = useRef<() => void>(() => undefined);
  const exhaustRef = useRef<UseOpPages['exhaust']>(() => undefined);

  /** Take the slot for one read. `null` when another holds it. */
  const begin = useCallback((live: boolean): AbortController | null => {
    if (reading.current) return null;
    reloading.current = live;
    return (reading.current = new AbortController());
  }, []);

  /** Keep a page asked for during a live reload until the reload ends. */
  const owe = useCallback((ask: Owed) => {
    if (!reloading.current) return;
    owed.current = { ...owed.current, ...ask };
    setLoading(true);
  }, []);

  /**
   * The read `mine` ended. The page the caller is owed goes first, so steady
   * signals cannot hold up a walk; a signal that arrived meanwhile stays
   * owed one more reload after it.
   */
  const finish = useCallback((mine: AbortController) => {
    if (reading.current !== mine) return;
    reading.current = null;
    reloading.current = false;
    setLoading(false);
    const { walk, page } = owed.current;
    owed.current = {};
    // A walk to the end covers a single page, whichever was asked for last.
    if (walk && !walk.options.signal?.aborted) exhaustRef.current(walk.maxPages, walk.options);
    else if (page) moreRef.current();
    if (dirty.current && !reading.current) {
      dirty.current = false;
      reloadRef.current();
    }
  }, []);

  /**
   * Start the listing again from nothing. A read in flight was asked before
   * this, so its answer may be older than the write that led here, or belong
   * to other params: it is let go, and does not hold up the next read.
   */
  const startAgain = useCallback(() => {
    const dropped = reading.current;
    reading.current = null;
    reloading.current = false;
    owed.current = {};
    dropped?.abort();
    dirty.current = false;
    setState(emptyPageState<R>());
    setLoading(false);
    setRefusal(null);
    setRestarted(null);
    setError(null);
  }, [setState]);

  /** A revoking refusal empties the listing and, on a synced op, the device. */
  const revoked = useCallback(
    (r: Refusal) => {
      if (!isRevoking(r)) return;
      setState(emptyPageState<R>());
      if (deviceCopy && isSyncable(op)) void deviceCopy.revokeOp(op.op);
    },
    [deviceCopy, op, setState],
  );

  /**
   * A read that got no answer is the hook's `error`; anything else is a bug
   * and stays thrown. A dropped read was aborted, and says nothing.
   */
  const failed = useCallback((e: unknown, mine: AbortController) => {
    if (reading.current !== mine) return;
    if (!(e instanceof OrdoNetworkError)) throw e;
    setError(e);
  }, []);

  const more = useCallback(() => {
    if (onDevice || !stateRef.current.hasMore) return;
    const mine = begin(false);
    if (!mine) return owe({ page: true });
    setLoading(true);
    void (async () => {
      try {
        const step = await nextPage<R>(client, opName, stateRef.current, { ...call, signal: mine.signal });
        if (reading.current !== mine) return;
        setError(null);
        setState(step.state);
        if (step.status === 'restart') {
          // The cursor is stale, the rows were not. Restarting is the whole
          // repair (§8: the token is not migrated).
          setRestarted(step.refusal);
          setRefusal(null);
        } else if (step.status === 'refused') {
          setRefusal(step.refusal);
          revoked(step.refusal);
        } else {
          setRefusal(null);
        }
      } catch (e) {
        failed(e, mine);
      } finally {
        finish(mine);
      }
    })();
  }, [client, opName, call, onDevice, revoked, failed, begin, owe, finish, setState]);
  moreRef.current = more;

  /**
   * A live invalidation: read again what is already on screen. The same
   * number of pages are fetched from the top and swapped in whole, so the
   * rows do not vanish while the new ones load and a user scrolled ten pages
   * down is not returned to page one.
   */
  const reload = useCallback(() => {
    if (onDevice) return;
    // Nothing on screen and nothing on its way: nothing to read again.
    if (!reading.current && stateRef.current.pagesFetched === 0) return;
    const mine = begin(true);
    if (!mine) {
      // A fetch is in flight. One more pass after it covers every signal
      // that arrived meanwhile, however many there were.
      dirty.current = true;
      return;
    }
    void (async () => {
      try {
        const pages = Math.max(1, stateRef.current.pagesFetched);
        const step = await collectAll<R>(client, opName, { ...call, maxPages: pages, signal: mine.signal });
        if (reading.current !== mine) return;
        setError(null);
        if (step.status === 'page') {
          // The same rows keep the array on screen (L4).
          const old = stateRef.current.rows;
          setState(sameRows(old, step.state.rows) ? { ...step.state, rows: old } : step.state);
          setRefusal(null);
        } else if (step.status === 'restart') {
          setState(step.state);
          setRestarted(step.refusal);
        } else {
          // The page owed would meet the same refusal.
          owed.current = {};
          setRefusal(step.refusal);
          revoked(step.refusal);
        }
      } catch (e) {
        failed(e, mine);
      } finally {
        finish(mine);
      }
    })();
  }, [client, opName, call, onDevice, revoked, failed, begin, finish, setState]);
  reloadRef.current = reload;

  const restart = startAgain;

  const exhaust = useCallback(
    (maxPages?: number, options: ExhaustOptions = {}) => {
      if (onDevice) return;
      // One walk at a time: a page or a reload in flight would interleave
      // with it and append rows twice (M4).
      const mine = begin(false);
      if (!mine) return owe({ walk: { maxPages, options } });
      // Two ways to end the walk: the caller's signal, which keeps the rows
      // so far, and a restart, which drops them.
      const stop = () => mine.abort();
      if (options.signal?.aborted) stop();
      options.signal?.addEventListener('abort', stop, { once: true });
      setLoading(true);
      void (async () => {
        try {
          const step = await collectAll<R>(client, opName, {
            ...call,
            ...(maxPages ? { maxPages } : {}),
            signal: mine.signal,
            ...(options.publishEvery ? { publishEvery: options.publishEvery } : {}),
            // The rows so far show while the walk goes on.
            onProgress: (so) => {
              if (reading.current === mine) setState(so);
            },
          });
          if (reading.current !== mine) return;
          setError(null);
          setState(step.state);
          if (step.status === 'restart') setRestarted(step.refusal);
          else if (step.status === 'refused') {
            setRefusal(step.refusal);
            revoked(step.refusal);
          } else setRefusal(null);
        } catch (e) {
          failed(e, mine);
        } finally {
          options.signal?.removeEventListener('abort', stop);
          finish(mine);
        }
      })();
    },
    [client, opName, call, onDevice, revoked, failed, begin, owe, finish, setState],
  );
  exhaustRef.current = exhaust;

  // A parameter change is a different listing, so the cursor from the old one
  // is meaningless — carrying it over would seek into another result set.
  // Only a change: strict mode runs effects twice on mount, and starting
  // again then would let go of the first page with nothing to ask for it.
  const listed = useRef(`${opName}:${key}`);
  useEffect(() => {
    const id = `${opName}:${key}`;
    if (listed.current === id) return;
    listed.current = id;
    startAgain();
  }, [key, opName, startAgain]);

  const first = useRef('');
  const beforeOpen = useRef(false);
  const openedRef = useRef(signal.opened);
  openedRef.current = signal.opened;
  useEffect(() => {
    // The first page starts at once, beside the subscribe, like `useOpQuery`.
    if (!enabled || !autoFirstPage || onDevice) return;
    const id = `${opName}:${key}`;
    if (first.current === id) return;
    first.current = id;
    if (!openedRef.current) beforeOpen.current = true;
    more();
  }, [enabled, autoFirstPage, opName, key, more, onDevice]);

  // The read opened on the stream after the first page began: read the pages
  // on screen once more, so a change in between is not missed.
  useEffect(() => {
    if (!signal.opened || !beforeOpen.current) return;
    beforeOpen.current = false;
    reloadRef.current();
  }, [signal.opened]);

  useEffect(() => {
    if (signal.tick > 0) reloadRef.current();
  }, [signal.tick]);

  if (onDevice) {
    const shown = (isRevoking(answer.refusal) ? [] : answer.rows) as readonly R[];
    const deviceState: PageState<R> = {
      rows: shown,
      cursor: null,
      hasMore: false,
      empty: shown.length === 0,
      pagesFetched: 1,
      stale: false,
      version: 1,
    };
    return {
      rows: shown,
      version: deviceState.version,
      state: deviceState,
      hasMore: false,
      empty: shown.length === 0 && answer.complete,
      loading: answer.loading,
      refusal: answer.refusal,
      error: null,
      revoked: isRevoking(answer.refusal),
      restarted: null,
      stale: false,
      more: () => undefined,
      restart: () => undefined,
      exhaust: () => undefined,
      refinement: refinementSurface(op),
      source: 'device',
      deviceFallback: null,
      deviceFallbackReason: null,
      complete: answer.complete,
      live: null,
    };
  }

  return {
    rows: state.rows,
    version: state.version,
    state,
    hasMore: state.hasMore,
    empty: state.empty && !state.hasMore,
    loading,
    refusal,
    error,
    revoked: isRevoking(refusal),
    restarted,
    stale: state.stale,
    more,
    restart,
    exhaust,
    refinement: refinementSurface(op),
    source: 'network',
    deviceFallback: answer.plan.use || answer.plan.why === 'no_device' ? null : answer.plan.why,
    deviceFallbackReason: answer.plan.use || answer.plan.why === 'no_device' ? null : answer.plan.detail,
    complete: true,
    live: signal.status,
  };
}
