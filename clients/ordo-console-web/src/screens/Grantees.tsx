import { useCallback, useEffect, useRef, useState, type FormEvent } from 'react';
import { ConsoleCallError, explain, SIGNED_OUT } from '../api';
import { listGrantees, setGrantee, type GranteeRow, type TenantGrantees } from '../grantees';
import { when } from '../shares';
import { listTenants, mayRun, standing, type Tenant } from '../tenants';
import { ANY_ROLE, TenantPicker } from './Shares';
import { useDeploymentTouch } from './useDeploymentTouch';
import './shares.css';

/** The row a turn-off dialog is open for. */
type Pending = GranteeRow | null;

/**
 * Grantees (docs/plan-federation-service-spaces.md I8): the calling spaces
 * of other deployments a tenant let in, for calls made as that deployment
 * itself, and turning a row on or off.
 *
 * It reads a tenant with the caller's touch at the deployment. The door
 * shows the list to a deployment person and to a manager or an owner of the
 * tenant, and lets a deployment person or an owner change a row, whoever set
 * it.
 */
export function Grantees(props: { onSignedOut: () => void }) {
  const [tenants, setTenants] = useState<Tenant[]>([]);
  const [tenant, setTenant] = useState('');
  const [data, setData] = useState<TenantGrantees | null>(null);
  const [pending, setPending] = useState<Pending>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const dialog = useRef<HTMLDialogElement>(null);
  const { atDeployment, prompt } = useDeploymentTouch();

  const act = useCallback(
    async (f: () => Promise<void>) => {
      setBusy(true);
      setError(null);
      setDone(null);
      try {
        await f();
      } catch (e) {
        if (e instanceof ConsoleCallError && SIGNED_OUT.has(e.code)) {
          props.onSignedOut();
          return;
        }
        if (e instanceof DOMException && e.name === 'AbortError') return;
        setError(explain(e));
      } finally {
        setBusy(false);
      }
    },
    [props],
  );

  useEffect(() => {
    // Once, on open: the tenants whose list the caller may read.
    void act(async () => {
      const r = await listTenants();
      setTenants(r.tenants.filter((t) => t.status !== 'reaped' && mayRun(t, 'std.space.grantees', ANY_ROLE)));
    });
  }, []);

  useEffect(() => {
    const d = dialog.current;
    if (!d) return;
    if (pending && !d.open) d.showModal();
    if (!pending && d.open) d.close();
  }, [pending]);

  const shown = tenants.find((t) => t.id === data?.tenant);
  // Among members only an owner turns a row on or off.
  const mayChange = mayRun(shown, 'std.space.setGrantee', ['owner']);

  const load = (id: string) => atDeployment(() => listGrantees(id)).then(setData);

  const show = (e: FormEvent) => {
    e.preventDefault();
    if (!tenant) return;
    void act(() => load(tenant));
  };

  const change = (row: GranteeRow, on: boolean) => {
    if (!data) return;
    const t = data.tenant;
    void act(async () => {
      await atDeployment(() => setGrantee(t, { grantee: row.grantee, from: row.from, on }));
      setDone(
        on
          ? `${row.grantee} from ${row.from} is let in again.`
          : `${row.grantee} from ${row.from} is turned off. Its next call is refused.`,
      );
      await load(t);
    });
  };

  const confirm = () => {
    const r = pending;
    setPending(null);
    if (r) change(r, false);
  };

  return (
    <>
      <h1>Grantees</h1>
      <p className="muted">
        Other deployments a tenant let in, each from one of its spaces, for calls made with nobody signed in.
      </p>
      <p role="status" className="ok">
        {done}
      </p>
      {error && (
        <p role="alert" className="error">
          {error}
        </p>
      )}
      <section aria-labelledby="grantees-title">
        <h2 id="grantees-title">Who a tenant let in</h2>
        {tenants.length === 0 ? (
          <p className="muted">
            No tenant is open to you here: there is none in service, or you hold no role in one.
          </p>
        ) : (
          <form onSubmit={show} className="picker">
            <TenantPicker id="grantees-tenant" tenants={tenants} value={tenant} onChange={setTenant} />
            <button type="submit" className="primary" disabled={busy || !tenant}>
              Show grantees
            </button>
            <p className="muted small">Reading a tenant asks for your touch at the deployment, once every 5 minutes.</p>
          </form>
        )}

        {data && !mayChange && (
          <p className="muted small">
            You are {shown ? standing(shown) : 'not a member'} here. Only an owner of this tenant turns a row on or off. Fix: ask an owner,
            or have one make you an owner on the People screen.
          </p>
        )}

        {data &&
          (data.grantees.length === 0 ? (
            <p>This tenant has let in no other deployment.</p>
          ) : (
            <div className="share-table" role="region" aria-labelledby="grantees-caption" tabIndex={0}>
              <table>
                <caption id="grantees-caption">Grantees let in to {data.tenant}</caption>
                <thead>
                  <tr>
                    <th scope="col">Grantee</th>
                    <th scope="col">Calling space</th>
                    <th scope="col">State</th>
                    <th scope="col">Set by</th>
                    <th scope="col">When</th>
                    <th scope="col">Actions</th>
                  </tr>
                </thead>
                <tbody>
                  {data.grantees.map((g) => (
                    <tr key={`${g.grantee}/${g.from}`}>
                      <th scope="row">
                        <span className="share-name">{g.grantee}</span>
                      </th>
                      <td data-label="Calling space" className="mono small">
                        {g.from}
                      </td>
                      <td data-label="State">
                        <span className={`pill pill-grantee-${g.on ? 'on' : 'off'}`}>{g.on ? 'On' : 'Off'}</span>
                      </td>
                      <td data-label="Set by" className="mono small">
                        {g.by || '-'}
                      </td>
                      <td data-label="When">{g.at ? when(g.at) : '-'}</td>
                      <td data-label="Actions">
                        {mayChange &&
                          (g.on ? (
                            <button
                              type="button"
                              className="danger"
                              disabled={busy}
                              aria-label={`Turn off ${g.grantee} from ${g.from}`}
                              onClick={() => setPending(g)}
                            >
                              Turn off
                            </button>
                          ) : (
                            <button
                              type="button"
                              disabled={busy}
                              aria-label={`Turn on ${g.grantee} from ${g.from}`}
                              onClick={() => change(g, true)}
                            >
                              Turn on
                            </button>
                          ))}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          ))}
      </section>

      <dialog ref={dialog} aria-labelledby="turn-off-title" onClose={() => setPending(null)}>
        <h1 id="turn-off-title">Turn off this grantee?</h1>
        <p>
          {pending?.grantee ?? ''} from {pending?.from ?? ''} is refused at its next call, on every replica. An owner can
          turn it on again here.
        </p>
        <div className="actions">
          <button type="button" className="danger" onClick={confirm}>
            Turn off
          </button>
          <button type="button" className="link" autoFocus onClick={() => setPending(null)}>
            Keep it on
          </button>
        </div>
      </dialog>
      {prompt}
    </>
  );
}
