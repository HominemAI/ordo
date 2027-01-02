import { useEffect, useRef, useState } from 'react';
import { ConsoleCallError, explain, get, ready, SIGNED_OUT, type DoorOnly, type Ready, type Runtime } from '../api';
import { Jobs, type JobsHealth } from './Jobs';
import { LogLines, StatusFacts, when } from './runtimeParts';

interface Warning {
  setting: string;
  value: string;
  since: string;
  message: string;
}

/** The identity service's keys that the door or the console checks tokens with (ordo-identity-keys, health.rs). */
interface KeySet {
  keys: number;
  /** How many times the service made or retired a key. Null from an older release of it. */
  changes: number | null;
  /** Null until the service confirmed the keys since the process started. */
  age_secs: number | null;
  last_check_worked_at: number | null;
  /** When the copy in use until then was stored. */
  stored_copy_from: number | null;
  last_error: { class: string; at: number } | null;
}

/** What the console says of itself. */
interface OwnHealth {
  identity_keys: KeySet;
  warnings: Warning[];
}

/** Health from the deployment's door (docs/plan-console.md 4.1). */
interface DoorHealth {
  ready: { status?: string; error?: string; message?: string };
  deep: JobsHealth & {
    status?: string;
    boot?: { revision?: string | null; applied_by?: string | null };
    /**
     * Settings an upgrade tightened that this running deployment still sets (owner, 2026-11-02), and the identity
     * service's keys when the door has not had them confirmed for too long.
     */
    warnings?: Warning[];
    identity_keys?: KeySet | null;
    error?: string;
    message?: string;
  };
  deploy: { nodes?: unknown[]; error?: string; message?: string };
}

function KeyFacts(props: { set: KeySet }) {
  const k = props.set;
  const error = k.last_error;
  return (
    <>
      <dt>Identity service's keys</dt>
      <dd>
        {k.keys} held
        {k.changes !== null && `, ${k.changes} made or retired so far`}
      </dd>
      <dt>Keys last confirmed</dt>
      <dd>
        {k.last_check_worked_at !== null
          ? `${when(k.last_check_worked_at)} (${k.age_secs ?? 0} s ago)`
          : k.stored_copy_from !== null
            ? `Not since it started. The stored copy is from ${when(k.stored_copy_from)}`
            : 'Never'}
      </dd>
      {error && (k.last_check_worked_at === null || error.at > k.last_check_worked_at) && (
        <>
          <dt>Last check of the keys</dt>
          <dd>
            <span className="error">
              Failed ({error.class}), {when(error.at)}
            </span>
          </dd>
        </>
      )}
    </>
  );
}

function Warnings(props: { label: string; warnings: Warning[] | undefined }) {
  if (!props.warnings || props.warnings.length === 0) return null;
  return (
    <div className="note" role="status" aria-label={props.label}>
      <h3>Warnings</h3>
      <ul>
        {props.warnings.map((w) => (
          <li key={w.setting}>
            <strong>{w.setting}</strong>: {w.message}
          </li>
        ))}
      </ul>
    </div>
  );
}

function DoorPart(props: { label: string; part: { status?: string; error?: string; message?: string } }) {
  return (
    <>
      <dt>{props.label}</dt>
      <dd>{props.part.error ? <span className="error">{props.part.message ?? props.part.error}</span> : (props.part.status ?? 'ok')}</dd>
    </>
  );
}

const POLL_MS = 4000;

/**
 * The home screen (docs/plan-console.md 4.1). It leads with the
 * supervisor, so it has something true to say when the deployment is down.
 */
export function Health(props: { onSignedOut: () => void; onRuntime: () => void; onDeployment: () => void }) {
  const [runtime, setRuntime] = useState<Runtime | DoorOnly | null>(null);
  const [door, setDoor] = useState<DoorHealth | null>(null);
  const [doorNote, setDoorNote] = useState<string | null>(null);
  const [console_, setConsole] = useState<Ready | null>(null);
  const [own, setOwn] = useState<OwnHealth | 'unread' | null>(null);
  const [error, setError] = useState<string | null>(null);
  const signedOut = useRef(props.onSignedOut);
  signedOut.current = props.onSignedOut;

  useEffect(() => {
    let live = true;
    let timer: number | undefined;
    const tick = async () => {
      try {
        const [r, h, d, o] = await Promise.all([
          get<Runtime | DoorOnly>('runtime'),
          ready().catch(() => null),
          get<DoorHealth>('door/health').catch((e: unknown) => e),
          get<OwnHealth>('health').catch(() => 'unread' as const),
        ]);
        if (!live) return;
        setRuntime(r);
        setConsole(h);
        setOwn(o);
        if (d instanceof ConsoleCallError) {
          if (SIGNED_OUT.has(d.code)) throw d;
          setDoor(null);
          setDoorNote(explain(d));
        } else {
          setDoor(d as DoorHealth);
          setDoorNote(null);
        }
        setError(null);
      } catch (e) {
        if (!live) return;
        if (e instanceof ConsoleCallError && SIGNED_OUT.has(e.code)) {
          signedOut.current();
          return;
        }
        setError(explain(e));
      }
      if (live) timer = window.setTimeout(() => void tick(), POLL_MS);
    };
    void tick();
    return () => {
      live = false;
      window.clearTimeout(timer);
    };
  }, []);

  const down = runtime?.mode === 'supervise' && ['crash-looping', 'held'].includes(runtime.status.state);

  return (
    <section className="card">
      <h1>Health</h1>
      {runtime === null && !error && <p className="muted">Loading…</p>}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      {runtime?.mode === 'door-only' && (
        <>
          <p>The console does not run the deployment here, so it cannot say whether it is running.</p>
          <p className="muted">{runtime.message}</p>
        </>
      )}
      {runtime?.mode === 'supervise' && (
        <>
          <h2>The deployment</h2>
          <StatusFacts status={runtime.status} />
          {down && (
            <>
              <LogLines lines={runtime.logs} open />
              <div className="actions">
                <button type="button" className="primary" onClick={props.onRuntime}>
                  Roll back
                </button>
                <span className="muted small">Opens Runtime, where you pick the revision.</span>
              </div>
            </>
          )}
          {!down && <LogLines lines={runtime.logs} />}
        </>
      )}
      <h2>The deployment's door</h2>
      {doorNote && (
        <p>
          {doorNote}{' '}
          <button type="button" className="link" onClick={props.onDeployment}>
            Open Connection
          </button>
        </p>
      )}
      {door && (
        <>
          <dl className="facts" aria-label="The deployment's door">
            <DoorPart label="Ready" part={door.ready} />
            <DoorPart label="Deep check" part={door.deep} />
            {door.deep.boot && (
              <>
                <dt>Started by</dt>
                <dd>
                  revision {door.deep.boot.revision ?? 'none'}, applied by {door.deep.boot.applied_by ?? 'nobody'}
                </dd>
              </>
            )}
            {door.deep.identity_keys && <KeyFacts set={door.deep.identity_keys} />}
            <dt>Nodes</dt>
            <dd>{door.deploy.error ? <span className="error">{door.deploy.message}</span> : (door.deploy.nodes?.length ?? 0)}</dd>
          </dl>
          <Warnings label="Warnings from the deployment" warnings={door.deep.warnings} />
        </>
      )}
      {door && <Jobs health={door.deep} />}
      {(console_ || own) && <h2>The console</h2>}
      {console_ && (
        <p>
          Its database is {console_.consoleDatabase === 'ok' ? 'reachable' : 'unreachable'}. The console keeps
          answering while the deployment is down.
        </p>
      )}
      {own === 'unread' && <p>The console could not say how its identity service's keys stand.</p>}
      {own && own !== 'unread' && (
        <>
          <dl className="facts" aria-label="The console">
            <KeyFacts set={own.identity_keys} />
          </dl>
          <Warnings label="Warnings from the console" warnings={own.warnings} />
        </>
      )}
    </section>
  );
}
