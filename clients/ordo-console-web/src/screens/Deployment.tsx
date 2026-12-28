import { useEffect, useState } from 'react';
import { ConsoleCallError, explain, SIGNED_OUT } from '../api';
import { readDoor, type Door } from '../deployment';

/**
 * The console's connection to the deployment: where its door is, and
 * whether it answers. Every call goes as the signed-in person.
 */
export function Deployment(props: { onSignedOut: () => void }) {
  const [door, setDoor] = useState<Door | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = async () => {
    setBusy(true);
    setError(null);
    try {
      setDoor(await readDoor());
    } catch (e) {
      if (e instanceof ConsoleCallError && SIGNED_OUT.has(e.code)) {
        props.onSignedOut();
        return;
      }
      setError(explain(e));
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    // Once, on open.
    void load();
  }, []);

  return (
    <section className="card">
      <h1>Connection</h1>
      {door === null && !error && <p className="muted">Loading…</p>}
      {door && (
        <>
          <p>
            You sign in at the identity service, and the console calls the deployment at{' '}
            <span className="mono">{door.door}</span> as you.
          </p>
          {door.reachable ? (
            <p className="ok">The deployment answers.</p>
          ) : (
            <p role="alert" className="error">
              The deployment did not answer{door.reachError ? `: ${door.reachError}` : '.'}
            </p>
          )}
        </>
      )}
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <div className="actions">
        <button type="button" disabled={busy} onClick={() => void load()}>
          Check again
        </button>
      </div>
    </section>
  );
}
