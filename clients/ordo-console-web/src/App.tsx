import { useCallback, useEffect, useState } from 'react';
import { ConsoleCallError, explain, get, handle, readStatus, SIGNED_OUT, type Session } from './api';
import { goSignIn, setIdentity, signOut, token } from './identity';
import { Home } from './screens/Home';

/**
 * Which screen shows. People sign in at the identity service, which sends
 * them back here; signed in, Home routes by the address
 * (`/d/<handle>/deploys`).
 */
export type View =
  | { kind: 'loading' }
  | { kind: 'failed'; message: string }
  | { kind: 'signin'; note: string }
  | { kind: 'home'; session: Session };

export function App() {
  const [view, setView] = useState<View>({ kind: 'loading' });

  /** Find out where the person stands: signed in, or off to the identity service. */
  const start = useCallback(async () => {
    try {
      setIdentity((await readStatus()).identity);
      try {
        await token();
      } catch (e) {
        if (!(e instanceof ConsoleCallError && SIGNED_OUT.has(e.code))) throw e;
        // No session there: go and sign in, and come back to this address.
        goSignIn();
        return;
      }
      setView({ kind: 'home', session: await get<Session>('session') });
    } catch (e) {
      if (e instanceof ConsoleCallError && SIGNED_OUT.has(e.code)) {
        setView({ kind: 'signin', note: 'You are signed out. Sign in again.' });
        return;
      }
      setView({ kind: 'failed', message: explain(e) });
    }
  }, []);

  useEffect(() => {
    void start();
  }, [start]);

  /** A call found the session gone. */
  const signedOut = useCallback(() => {
    setView({ kind: 'signin', note: 'You are signed out. Sign in again.' });
  }, []);

  let screen;
  switch (view.kind) {
    case 'loading':
      screen = <p className="muted" aria-live="polite">Loading…</p>;
      break;
    case 'failed':
      screen = (
        <section className="card">
          <h1>The console did not answer</h1>
          <p role="alert" className="error">{view.message}</p>
          <button type="button" onClick={() => void start()}>Try again</button>
        </section>
      );
      break;
    case 'signin':
      screen = (
        <section className="card">
          <h1>Sign in</h1>
          <p role="status">{view.note}</p>
          <p>You sign in at the deployment's identity service with your passkey. It brings you back here.</p>
          <div className="actions">
            <button type="button" className="primary" onClick={goSignIn}>
              Sign in
            </button>
          </div>
        </section>
      );
      break;
    case 'home':
      screen = (
        <Home
          session={view.session}
          onSignedOut={signedOut}
          onSignOut={async () => {
            await signOut();
            setView({ kind: 'signin', note: 'You are signed out.' });
          }}
        />
      );
      break;
  }

  return (
    <div className="page">
      {view.kind !== 'home' && (
        <header className="bar">
          <span className="brand">Ordo console</span>
          <span className="muted handle">{handle}</span>
        </header>
      )}
      {view.kind === 'home' ? screen : <main className="narrow">{screen}</main>}
    </div>
  );
}
